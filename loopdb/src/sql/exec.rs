//! Executor: runs plans against a transaction.
//!
//! * Expressions use SQL three-valued logic (TRUE / FALSE / NULL).
//! * SELECT is push-based: the scan calls a closure per row, joins nest
//!   those closures (nested-loop join), and the closure returns `false` to
//!   stop early once LIMIT is satisfied.
//! * UPDATE and DELETE first collect the target rows, then modify them, so a
//!   statement never sees its own writes while scanning (the "Halloween
//!   problem").
//!
//! See docs/loopdb/07-sql-layer.md §6.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Bound;

use super::ast::{BinOp, JoinKind};
use super::catalog::{self, IndexDef, TableDef};
use super::plan::*;
use super::stats::Collector;
pub use super::subquery::Env;
use super::subquery::Runner;
use super::value::{
    decode_columns, encode_key, encode_key_value, encode_row, prefix_successor, DataType, Value,
};
use super::vector::{self, Consumer};
use crate::btree::BTree;
use crate::error::{Error, Result};
use crate::store::{PageRead, PageWrite};

pub type Sink<'a> = &'a mut dyn FnMut(Vec<Value>) -> Result<()>;

// ---------------------------------------------------------------- expressions

pub fn eval(e: &BExpr, row: &[Value], params: &Env) -> Result<Value> {
    Ok(match e {
        BExpr::Const(v) => v.clone(),
        BExpr::Col(i) => row[*i].clone(),
        BExpr::Param(i) => params.get(*i).cloned().ok_or_else(|| {
            Error::sql(
                "08P01",
                format!("no value supplied for parameter ${}", i + 1),
            )
        })?,
        BExpr::Outer(k, _) => params
            .outer
            .get(*k)
            .cloned()
            .ok_or_else(|| Error::sql("XX000", "outer reference out of range"))?,
        BExpr::Sub(s) => {
            let args = s
                .args
                .iter()
                .map(|a| eval(a, row, params))
                .collect::<Result<Vec<_>>>()?;
            let test = match &s.test {
                Some(t) => Some(eval(t, row, params)?),
                None => None,
            };
            params.run.subquery(s.id, args, test, params)?
        }
        BExpr::Neg(x) => match eval(x, row, params)? {
            Value::Null => Value::Null,
            v => Value::Int(as_int(v)?.checked_neg().ok_or_else(overflow)?),
        },
        BExpr::Not(x) => match truth(eval(x, row, params)?)? {
            None => Value::Null,
            Some(b) => Value::Bool(!b),
        },
        BExpr::Bin(BinOp::And, l, r) => {
            // FALSE AND anything = FALSE, even NULL; short-circuit on FALSE.
            let a = truth(eval(l, row, params)?)?;
            if a == Some(false) {
                return Ok(Value::Bool(false));
            }
            match (a, truth(eval(r, row, params)?)?) {
                (_, Some(false)) => Value::Bool(false),
                (Some(true), Some(true)) => Value::Bool(true),
                _ => Value::Null,
            }
        }
        BExpr::Bin(BinOp::Or, l, r) => {
            let a = truth(eval(l, row, params)?)?;
            if a == Some(true) {
                return Ok(Value::Bool(true));
            }
            match (a, truth(eval(r, row, params)?)?) {
                (_, Some(true)) => Value::Bool(true),
                (Some(false), Some(false)) => Value::Bool(false),
                _ => Value::Null,
            }
        }
        BExpr::Bin(op, l, r) => binary(*op, eval(l, row, params)?, eval(r, row, params)?)?,
        BExpr::IsNull(x, negated) => Value::Bool(eval(x, row, params)?.is_null() != *negated),
        BExpr::InList(x, list, negated) => {
            let v = eval(x, row, params)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            let mut found = false;
            for item in list {
                match compare(&v, &eval(item, row, params)?)? {
                    None => saw_null = true,
                    Some(std::cmp::Ordering::Equal) => {
                        found = true;
                        break;
                    }
                    Some(_) => {}
                }
            }
            match (found, saw_null) {
                (true, _) => Value::Bool(!negated),
                (false, true) => Value::Null,
                (false, false) => Value::Bool(*negated),
            }
        }
        BExpr::Like(x, p, negated) => match (eval(x, row, params)?, eval(p, row, params)?) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (s, p) => {
                let s = as_text(s);
                let p = as_text(p);
                Value::Bool(like(s.as_bytes(), p.as_bytes()) != *negated)
            }
        },
        BExpr::Cast(x, ty) => eval(x, row, params)?.coerce(*ty)?,
        BExpr::Case(branches, otherwise) => {
            for (c, v) in branches {
                if truth(eval(c, row, params)?)? == Some(true) {
                    return eval(v, row, params);
                }
            }
            eval(otherwise, row, params)?
        }
        BExpr::Func(f, args) => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, params)?);
            }
            match f {
                Scalar::Coalesce => vals
                    .into_iter()
                    .find(|v| !v.is_null())
                    .unwrap_or(Value::Null),
                Scalar::Substr => substr(vals)?,
                _ => match vals.pop().unwrap() {
                    Value::Null => Value::Null,
                    v => match f {
                        Scalar::Lower => Value::Text(as_text(v).to_lowercase()),
                        Scalar::Upper => Value::Text(as_text(v).to_uppercase()),
                        Scalar::Length => Value::Int(as_text(v).chars().count() as i64),
                        Scalar::Abs => Value::Int(as_int(v)?.checked_abs().ok_or_else(overflow)?),
                        Scalar::Coalesce | Scalar::Substr => unreachable!(),
                    },
                },
            }
        }
    })
}

/// `substr(s, from[, count])` as in PostgreSQL: the characters at
/// positions `from .. from + count` (counted from 1) that exist, so a
/// start before 1 takes fewer; a negative count is an error.
fn substr(vals: Vec<Value>) -> Result<Value> {
    if vals.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let mut it = vals.into_iter();
    let s = as_text(it.next().unwrap());
    let from = as_int(it.next().unwrap())?;
    let end = match it.next() {
        None => i64::MAX,
        Some(n) => {
            let n = as_int(n)?;
            if n < 0 {
                return Err(Error::sql("22011", "negative substring length not allowed"));
            }
            from.saturating_add(n)
        }
    };
    // Positions from..end, as 0-based character offsets.
    let skip = from.max(1) - 1;
    let take = (end.max(1) - 1).saturating_sub(skip);
    Ok(Value::Text(
        s.chars().skip(skip as usize).take(take as usize).collect(),
    ))
}

pub(super) fn overflow() -> Error {
    Error::sql("22003", "bigint out of range")
}

pub(super) fn as_int(v: Value) -> Result<i64> {
    match v.coerce(DataType::Int)? {
        Value::Int(i) => Ok(i),
        _ => unreachable!(),
    }
}

pub(super) fn as_text(v: Value) -> String {
    match v {
        Value::Text(s) => s,
        other => other.to_pg_text().unwrap_or_default(),
    }
}

/// SQL truth value of a boolean expression result.
pub fn truth(v: Value) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(b)),
        other => match other.coerce(DataType::Bool) {
            Ok(Value::Bool(b)) => Ok(Some(b)),
            _ => Err(Error::sql(
                "42804",
                "argument of WHERE/ON/HAVING must be type boolean",
            )),
        },
    }
}

pub(super) fn all_true(conds: &[BExpr], row: &[Value], params: &Env) -> Result<bool> {
    for c in conds {
        if truth(eval(c, row, params)?)? != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compare two values; `None` if either is NULL. A text value compared with
/// a typed value is converted first (PostgreSQL's "unknown literal" rule).
pub(super) fn compare(a: &Value, b: &Value) -> Result<Option<std::cmp::Ordering>> {
    Ok(match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Text(_), other) => {
            let t = other.data_type().unwrap();
            return compare(&a.clone().coerce(t)?, other);
        }
        (other, Value::Text(_)) => {
            let t = other.data_type().unwrap();
            return compare(other, &b.clone().coerce(t)?);
        }
        (x, y) => {
            return Err(Error::sql(
                "42883",
                format!(
                    "operator does not exist: {} = {}",
                    x.data_type().unwrap().name(),
                    y.data_type().unwrap().name()
                ),
            ))
        }
    })
}

pub(super) fn binary(op: BinOp, a: Value, b: Value) -> Result<Value> {
    use std::cmp::Ordering::*;
    if op.is_comparison() {
        let Some(ord) = compare(&a, &b)? else {
            return Ok(Value::Null);
        };
        return Ok(Value::Bool(match op {
            BinOp::Eq => ord == Equal,
            BinOp::NotEq => ord != Equal,
            BinOp::Lt => ord == Less,
            BinOp::LtEq => ord != Greater,
            BinOp::Gt => ord == Greater,
            BinOp::GtEq => ord != Less,
            _ => unreachable!(),
        }));
    }
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    if op == BinOp::Concat {
        return Ok(Value::Text(as_text(a) + &as_text(b)));
    }
    let (x, y) = (as_int(a)?, as_int(b)?);
    let r = match op {
        BinOp::Add => x.checked_add(y),
        BinOp::Sub => x.checked_sub(y),
        BinOp::Mul => x.checked_mul(y),
        BinOp::Div | BinOp::Mod => {
            if y == 0 {
                return Err(Error::sql("22012", "division by zero"));
            }
            // Integer division truncates toward zero, like PostgreSQL.
            if op == BinOp::Div {
                x.checked_div(y)
            } else {
                x.checked_rem(y)
            }
        }
        _ => unreachable!(),
    };
    r.map(Value::Int).ok_or_else(overflow)
}

/// SQL LIKE: `%` matches any run, `_` one character, `\` escapes.
/// Iterative two-pointer matcher with backtracking to the last `%`.
pub fn like(s: &[u8], p: &[u8]) -> bool {
    let s: Vec<char> = String::from_utf8_lossy(s).chars().collect();
    let p: Vec<char> = String::from_utf8_lossy(p).chars().collect();
    let (mut si, mut pi) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == '%' {
            star = Some((pi, si));
            pi += 1;
            continue;
        }
        if pi < p.len() {
            let (lit, len) = if p[pi] == '\\' && pi + 1 < p.len() {
                (Some(p[pi + 1]), 2)
            } else if p[pi] == '_' {
                (None, 1)
            } else {
                (Some(p[pi]), 1)
            };
            if lit.is_none_or(|c| c == s[si]) {
                si += 1;
                pi += len;
                continue;
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == '%')
}

// ---------------------------------------------------------------- key ranges

pub(super) enum Bounds {
    /// A predicate compared a key column with NULL: no row can match.
    Empty,
    Range(Bound<Vec<u8>>, Bound<Vec<u8>>),
}

fn key_columns<'a>(table: &'a TableDef, access_index: Option<usize>) -> &'a [usize] {
    match access_index {
        None => &table.pk,
        Some(i) => &table.indexes[i].columns,
    }
}

pub(super) fn bounds(
    table: &TableDef,
    access: &Access,
    row: &[Value],
    params: &Env,
) -> Result<Bounds> {
    let Access::Key {
        index,
        eq,
        lower,
        upper,
    } = access
    else {
        return Ok(Bounds::Range(Bound::Unbounded, Bound::Unbounded));
    };
    let cols = key_columns(table, *index);
    let typed = |e: &BExpr, col: usize| -> Result<Value> {
        eval(e, row, params)?.coerce(table.columns[col].ty)
    };
    let mut prefix = Vec::new();
    for (e, &c) in eq.iter().zip(cols) {
        let v = typed(e, c)?;
        if v.is_null() {
            return Ok(Bounds::Empty);
        }
        encode_key_value(&v, &mut prefix);
    }
    let next_col = cols.get(eq.len()).copied();
    let with = |e: &BExpr| -> Result<Option<Vec<u8>>> {
        let v = typed(e, next_col.unwrap())?;
        if v.is_null() {
            return Ok(None);
        }
        let mut k = prefix.clone();
        encode_key_value(&v, &mut k);
        Ok(Some(k))
    };
    let lo = match lower {
        Some((inclusive, e)) => match with(e)? {
            None => return Ok(Bounds::Empty),
            Some(k) if *inclusive => Bound::Included(k),
            Some(k) => match prefix_successor(&k) {
                Some(s) => Bound::Included(s),
                None => return Ok(Bounds::Empty),
            },
        },
        None if prefix.is_empty() => Bound::Unbounded,
        None => Bound::Included(prefix.clone()),
    };
    let hi = match upper {
        Some((inclusive, e)) => match with(e)? {
            None => return Ok(Bounds::Empty),
            Some(k) if *inclusive => prefix_successor(&k).map_or(Bound::Unbounded, Bound::Excluded),
            Some(k) => Bound::Excluded(k),
        },
        None => prefix_successor(&prefix).map_or(Bound::Unbounded, Bound::Excluded),
    };
    Ok(Bounds::Range(lo, hi))
}

fn as_ref_bound(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Call `f(primary_key_bytes, row)` for every row in the access range.
/// `f` returns `false` to stop.
fn iterate<T: PageRead>(
    tx: &T,
    table: &TableDef,
    access: &Access,
    b: &Bounds,
    f: &mut dyn FnMut(Vec<u8>, Vec<Value>) -> Result<bool>,
) -> Result<()> {
    iterate_cols(tx, table, access, b, None, f)
}

/// `iterate_raw` over a source: its table's B-tree, or the rows of a
/// subquery in FROM (run once per argument values, `Runtime::rows`).
pub(super) fn scan_raw<T: PageRead>(
    tx: &T,
    src: &Source,
    b: &Bounds,
    params: &Env,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    let Some(d) = &src.derived else {
        return iterate_raw(tx, &src.table, &src.access, b, f);
    };
    // A FROM subquery has no index, so no bounds: it is read whole.
    let args = d
        .args
        .iter()
        .map(|a| eval(a, &[], params))
        .collect::<Result<Vec<_>>>()?;
    let rows = params.run.rows(d.id, args, params)?;
    for r in rows.iter() {
        if !f(&[], r)? {
            break;
        }
    }
    Ok(())
}

/// `scan_raw`, decoding only the columns `needed` marks (the source's
/// own slice of `SelectPlan::decode`; `None`: all).
fn scan_cols<T: PageRead>(
    tx: &T,
    src: &Source,
    b: &Bounds,
    needed: Option<&[bool]>,
    params: &Env,
    f: &mut dyn FnMut(Vec<Value>) -> Result<bool>,
) -> Result<()> {
    let types = src.table.types();
    scan_raw(tx, src, b, params, &mut |_, bytes| {
        f(decode_columns(bytes, &types, needed)?)
    })
}

/// `iterate`, decoding only the columns `needed` marks (the table's own
/// slice of `SelectPlan::decode`; `None`: all).
fn iterate_cols<T: PageRead>(
    tx: &T,
    table: &TableDef,
    access: &Access,
    b: &Bounds,
    needed: Option<&[bool]>,
    f: &mut dyn FnMut(Vec<u8>, Vec<Value>) -> Result<bool>,
) -> Result<()> {
    let types = table.types();
    iterate_raw(tx, table, access, b, &mut |pk, bytes| {
        f(pk.to_vec(), decode_columns(bytes, &types, needed)?)
    })
}

/// This table's slice of the plan's decoded columns.
fn own_columns<'p>(p: &'p SelectPlan, src: &Source) -> Option<&'p [bool]> {
    p.decode
        .as_deref()
        .map(|d| &d[src.offset..src.offset + src.table.columns.len()])
}

/// `iterate` without decoding: `f(primary_key_bytes, encoded_row)`. The
/// vectorized executor decodes straight into columns (`vector.rs`).
pub(super) fn iterate_raw<T: PageRead>(
    tx: &T,
    table: &TableDef,
    access: &Access,
    b: &Bounds,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    let Bounds::Range(lo, hi) = b else {
        return Ok(());
    };
    let data = BTree::open(table.root);
    match access {
        Access::Key { index: Some(i), .. } => {
            let ix = BTree::open(table.indexes[*i].root);
            for item in ix.range(tx, as_ref_bound(lo), as_ref_bound(hi))? {
                let (_, pk) = item?;
                let bytes = data.get(tx, &pk)?.ok_or_else(|| {
                    Error::Corrupt(format!(
                        "index {} points at a missing row",
                        table.indexes[*i].name
                    ))
                })?;
                if !f(&pk, &bytes)? {
                    return Ok(());
                }
            }
        }
        _ => {
            // In place: the scan copies nothing out of the page.
            data.range(tx, as_ref_bound(lo), as_ref_bound(hi))?
                .visit(f)?;
        }
    }
    Ok(())
}

// --------------------------------------------------------------------- SELECT

fn count_arg(e: &Option<BExpr>, params: &Env, what: &str) -> Result<Option<u64>> {
    let Some(e) = e else { return Ok(None) };
    match eval(e, &[], params)?.coerce(DataType::Int)? {
        Value::Null => Ok(None),
        Value::Int(n) if n >= 0 => Ok(Some(n as u64)),
        _ => Err(Error::sql(
            if what == "LIMIT" { "2201W" } else { "2201X" },
            format!("{what} must not be negative"),
        )),
    }
}

/// Per-execution state of a join level: what a hash or merge join reads
/// from its table once, on the first outer row.
enum LevelState {
    Unbuilt,
    Hash(HashTable),
    Merge(MergeState),
}

/// The inner rows of a hash join, grouped by the hash of their key.
///
/// Only the 64-bit hash is stored, not the key: every candidate row is
/// checked against all join conditions anyway (the key equality among
/// them), so a collision only adds a candidate that check rejects. That
/// saves allocating a key per row. The rows sit in one vector sorted by
/// hash; `groups` maps a hash to its slice.
///
/// The hasher is `RandomState`, seeded per query: with a fixed seed, data
/// chosen to collide (all keys one hash) would make every probe scan every
/// row.
struct HashTable {
    hasher: RandomState,
    rows: Vec<Vec<Value>>,
    groups: HashMap<u64, (usize, usize)>,
}

impl HashTable {
    /// The hash of `cols` of `row`; `None` if one is NULL (NULL = x is
    /// never true).
    fn key(&self, row: &[Value], cols: &[usize]) -> Option<u64> {
        let mut h = self.hasher.build_hasher();
        for &c in cols {
            if row[c].is_null() {
                return None;
            }
            row[c].hash(&mut h);
        }
        Some(h.finish())
    }
}

struct MergeState {
    /// The inner rows with a non-NULL key, sorted by it: `keys[i]` is the
    /// key of `rows[i]`.
    keys: Vec<Value>,
    rows: Vec<Vec<Value>>,
    /// `rows[start..end]` have key `last`, the previous outer key.
    start: usize,
    end: usize,
    last: Option<Value>,
}

/// The rows of `src` its access path returns (constants only: a hash or
/// merge join reads its table once), minus those `build_filter` rejects.
fn read_once<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    src: &Source,
    build_filter: &[BExpr],
    params: &Env,
) -> Result<Vec<Vec<Value>>> {
    let b = bounds(&src.table, &src.access, &[], params)?;
    let mut out = Vec::new();
    // Conditions refer to the combined row; only this table's range of
    // it is filled.
    let own = src.offset..src.offset + src.table.columns.len();
    if let Some(needed) = p.decode.as_deref() {
        // In batches (docs/loopdb/23-tpch.md).
        let mut keep = Keep {
            own: own.clone(),
            out: &mut out,
        };
        vector::scan(tx, src, &b, build_filter, needed, params, &mut keep)?;
        return Ok(out);
    }
    let mut tmp = vec![Value::Null; own.end];
    scan_cols(tx, src, &b, None, params, &mut |r| {
        if build_filter.is_empty() {
            out.push(r);
            return Ok(true);
        }
        place(&mut tmp, own.start, r);
        if all_true(build_filter, &tmp, params)? {
            out.push(
                tmp[own.clone()]
                    .iter_mut()
                    .map(|v| std::mem::replace(v, Value::Null))
                    .collect(),
            );
        }
        Ok(true)
    })?;
    Ok(out)
}

/// Build rows from the batches of `vector::scan`: this table's columns.
struct Keep<'a> {
    own: std::ops::Range<usize>,
    out: &'a mut Vec<Vec<Value>>,
}

impl Consumer for Keep<'_> {
    fn row(&mut self, row: &[Value]) -> Result<bool> {
        self.out.push(row[self.own.clone()].to_vec());
        Ok(true)
    }

    fn batch(&mut self, b: &vector::Batch, _width: usize) -> Result<bool> {
        for i in 0..b.n {
            self.out
                .push(self.own.clone().map(|c| b.value(c, i)).collect());
        }
        Ok(true)
    }
}

/// The levels after the first, for each row of the first table's
/// batches (`vector::scan`).
struct JoinRest<'a, T: PageRead> {
    tx: &'a T,
    p: &'a SelectPlan,
    params: &'a Env<'a>,
    states: &'a mut [LevelState],
    f: &'a mut dyn FnMut(&[Value]) -> Result<bool>,
    row: Vec<Value>,
}

impl<T: PageRead> Consumer for JoinRest<'_, T> {
    fn row(&mut self, row: &[Value]) -> Result<bool> {
        self.row.clone_from_slice(row);
        join_level(
            self.tx,
            self.p,
            1,
            &mut self.row,
            self.params,
            self.states,
            self.f,
        )
    }

    fn batch(&mut self, b: &vector::Batch, _width: usize) -> Result<bool> {
        for i in 0..b.n {
            b.row_into(i, &mut self.row);
            if !join_level(
                self.tx,
                self.p,
                1,
                &mut self.row,
                self.params,
                self.states,
                self.f,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Rows of the inner table that may join the current outer row, by
/// method; every one is still checked against all conditions.
fn candidates<'s, T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    src: &Source,
    state: &'s mut LevelState,
    row: &[Value],
    params: &Env,
) -> Result<&'s [Vec<Value>]> {
    match &src.method {
        JoinMethod::NestedLoop => unreachable!("nested loops read per row"),
        JoinMethod::Hash {
            outer,
            inner,
            build_filter,
        } => {
            if matches!(state, LevelState::Unbuilt) {
                let mut t = HashTable {
                    hasher: RandomState::new(),
                    rows: Vec::new(),
                    groups: HashMap::new(),
                };
                let mut hashed: Vec<(u64, Vec<Value>)> =
                    read_once(tx, p, src, build_filter, params)?
                        .into_iter()
                        .filter_map(|r| t.key(&r, inner).map(|h| (h, r)))
                        .collect();
                // Stable: within a key, rows stay in scan order, so the output
                // order does not depend on the per-query hash seed.
                hashed.sort_by_key(|p| p.0);
                t.rows.reserve(hashed.len());
                for (h, r) in hashed {
                    let at = t.rows.len();
                    t.groups.entry(h).or_insert((at, at)).1 = at + 1;
                    t.rows.push(r);
                }
                *state = LevelState::Hash(t);
            }
            let LevelState::Hash(t) = state else {
                unreachable!()
            };
            Ok(match t.key(row, outer).and_then(|h| t.groups.get(&h)) {
                Some(&(a, b)) => &t.rows[a..b],
                None => &[],
            })
        }
        JoinMethod::Merge {
            outer,
            inner,
            build_filter,
        } => {
            if matches!(state, LevelState::Unbuilt) {
                let mut pairs: Vec<(Value, Vec<Value>)> =
                    read_once(tx, p, src, build_filter, params)?
                        .into_iter()
                        .map(|r| (r[*inner].clone(), r))
                        .filter(|(k, _)| !k.is_null())
                        .collect();
                // Stable, and linear when the scan was already in order.
                pairs.sort_by(|a, b| a.0.sort_cmp(&b.0));
                let (keys, rows) = pairs.into_iter().unzip();
                *state = LevelState::Merge(MergeState {
                    keys,
                    rows,
                    start: 0,
                    end: 0,
                    last: None,
                });
            }
            let LevelState::Merge(m) = state else {
                unreachable!()
            };
            let v = &row[*outer];
            if v.is_null() {
                return Ok(&[]);
            }
            if m.last.as_ref() != Some(v) {
                if m.last.as_ref().is_some_and(|l| v.sort_cmp(l).is_lt()) {
                    // The planner only merges on an ordered first table;
                    // never answer from a broken assumption.
                    return Err(Error::sql("XX000", "merge join input is not in key order"));
                }
                let mut i = m.end;
                while i < m.keys.len() && m.keys[i].sort_cmp(v).is_lt() {
                    i += 1;
                }
                let mut j = i;
                while j < m.keys.len() && m.keys[j] == *v {
                    j += 1;
                }
                (m.start, m.end, m.last) = (i, j, Some(v.clone()));
            }
            Ok(&m.rows[m.start..m.end])
        }
    }
}

/// Write `values` into `row` from column `at`.
fn place(row: &mut [Value], at: usize, values: impl IntoIterator<Item = Value>) {
    for (slot, v) in row[at..].iter_mut().zip(values) {
        *slot = v;
    }
}

fn join_level<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    level: usize,
    row: &mut [Value],
    params: &Env,
    states: &mut [LevelState],
    f: &mut dyn FnMut(&[Value]) -> Result<bool>,
) -> Result<bool> {
    let Some(src) = p.sources.get(level) else {
        return f(row);
    };
    let (state, rest) = states.split_first_mut().expect("one state per level");
    let mut matched = false;
    let mut keep_going = true;
    // One inner row: the same checks for every method.
    let mut one = |r: &mut dyn Iterator<Item = Value>,
                   row: &mut [Value],
                   rest: &mut [LevelState],
                   matched: &mut bool|
     -> Result<bool> {
        place(row, src.offset, r);
        if !all_true(&src.on, row, params)? {
            return Ok(true);
        }
        *matched = true;
        // Semi- and anti-joins need one match, not all of them: stop
        // reading this level (the outer row is decided after the loop).
        if matches!(src.kind, JoinKind::Semi | JoinKind::Anti) {
            return Ok(false);
        }
        if !all_true(&src.filters, row, params)? {
            return Ok(true);
        }
        join_level(tx, p, level + 1, row, params, rest, f)
    };
    match &src.method {
        // The first table of a join, in batches (docs/loopdb/23-tpch.md):
        // its conditions over each batch, then the other levels per row.
        JoinMethod::NestedLoop if level == 0 && p.decode.is_some() => {
            let b = bounds(&src.table, &src.access, row, params)?;
            let conds: Vec<BExpr> = src.on.iter().chain(&src.filters).cloned().collect();
            let mut next = JoinRest {
                tx,
                p,
                params,
                states: rest,
                f,
                row: vec![Value::Null; p.width],
            };
            let needed = p.decode.as_deref().unwrap();
            vector::scan(tx, src, &b, &conds, needed, params, &mut next)?;
            return Ok(true);
        }
        JoinMethod::NestedLoop => {
            let b = bounds(&src.table, &src.access, row, params)?;
            let needed = own_columns(p, src);
            scan_cols(tx, src, &b, needed, params, &mut |r| {
                keep_going = one(&mut r.into_iter(), row, rest, &mut matched)?;
                Ok(keep_going)
            })?;
        }
        _ => {
            let cands = candidates(tx, p, src, state, row, params)?;
            for r in cands {
                keep_going = one(&mut r.iter().cloned(), row, rest, &mut matched)?;
                if !keep_going {
                    break;
                }
            }
        }
    }
    match src.kind {
        JoinKind::Inner => {}
        JoinKind::Left => {
            if keep_going && !matched {
                let nulls = std::iter::repeat_n(Value::Null, src.table.columns.len());
                place(row, src.offset, nulls);
                if all_true(&src.filters, row, params)? {
                    keep_going = join_level(tx, p, level + 1, row, params, rest, f)?;
                }
            }
        }
        // The loop stopped at the first match (`keep_going` is false then
        // only for that reason): the outer row goes on once, or not at all.
        // Nothing reads the subquery's columns afterwards.
        JoinKind::Semi | JoinKind::Anti => {
            debug_assert!(src.filters.is_empty());
            keep_going = if matched == (src.kind == JoinKind::Semi) {
                join_level(tx, p, level + 1, row, params, rest, f)?
            } else {
                true
            };
        }
    }
    Ok(keep_going)
}

fn for_each_input<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    params: &Env,
    f: &mut dyn FnMut(&[Value]) -> Result<bool>,
) -> Result<()> {
    if let Some(c) = &p.const_filter {
        if truth(eval(c, &[], params)?)? != Some(true) {
            return Ok(());
        }
    }
    // The combined row keeps the FROM clause's layout whatever order the
    // tables are joined in: each level writes its own column range, so a
    // column number means the same at every level and in every
    // expression. Columns of tables not joined yet hold stale values, and
    // no condition at this level refers to them.
    let mut row = vec![Value::Null; p.width];
    let mut states: Vec<LevelState> = p.sources.iter().map(|_| LevelState::Unbuilt).collect();
    join_level(tx, p, 0, &mut row, params, &mut states, f)?;
    Ok(())
}

pub(super) enum AggState {
    Count(i64),
    /// `count(DISTINCT x)`: the values seen, as keys.
    Distinct(std::collections::HashSet<Vec<u8>>),
    Sum(Option<i64>),
    Min(Option<Value>),
    Max(Option<Value>),
}

impl AggState {
    pub(super) fn new(f: AggFunc) -> AggState {
        match f {
            AggFunc::CountStar | AggFunc::Count => AggState::Count(0),
            AggFunc::CountDistinct => AggState::Distinct(Default::default()),
            AggFunc::Sum => AggState::Sum(None),
            AggFunc::Min => AggState::Min(None),
            AggFunc::Max => AggState::Max(None),
        }
    }

    pub(super) fn update(&mut self, agg: &Agg, row: &[Value], params: &Env) -> Result<()> {
        let v = match &agg.arg {
            Some(e) => eval(e, row, params)?,
            None => Value::Bool(true), // count(*)
        };
        self.add(v)
    }

    /// One argument value (`count(*)` passes any non-NULL value).
    pub(super) fn add(&mut self, v: Value) -> Result<()> {
        if v.is_null() {
            return Ok(()); // aggregates skip NULLs
        }
        match self {
            AggState::Count(n) => *n += 1,
            AggState::Distinct(seen) => {
                seen.insert(super::value::encode_key([&v]));
            }
            AggState::Sum(s) => {
                let x = as_int(v)?;
                *s = Some(s.unwrap_or(0).checked_add(x).ok_or_else(overflow)?);
            }
            AggState::Min(m) => {
                if m.as_ref().is_none_or(|cur| v.sort_cmp(cur).is_lt()) {
                    *m = Some(v);
                }
            }
            AggState::Max(m) => {
                if m.as_ref().is_none_or(|cur| v.sort_cmp(cur).is_gt()) {
                    *m = Some(v);
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Value {
        match self {
            AggState::Count(n) => Value::Int(n),
            AggState::Distinct(seen) => Value::Int(seen.len() as i64),
            AggState::Sum(s) => s.map_or(Value::Null, Value::Int),
            AggState::Min(m) | AggState::Max(m) => m.unwrap_or(Value::Null),
        }
    }
}

/// Run a SELECT, sending each output row to `sink`. Returns the row count.
pub fn execute_select<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    params: &[Value],
    sink: Sink,
) -> Result<u64> {
    let run = Runner::new(tx, p);
    let env = Env {
        params,
        outer: &[],
        run: &run,
    };
    execute_select_env(tx, p, &env, sink)
}

/// `execute_select` in a given environment: a subquery's, with its
/// outer values and the runtime of its own subqueries.
pub(super) fn execute_select_env<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    params: &Env,
    sink: Sink,
) -> Result<u64> {
    let limit = count_arg(&p.limit, params, "LIMIT")?;
    let offset = count_arg(&p.offset, params, "OFFSET")?.unwrap_or(0);
    if limit == Some(0) {
        return Ok(0);
    }

    let project = |row: &[Value]| -> Result<Vec<Value>> {
        p.outputs.iter().map(|e| eval(e, row, params)).collect()
    };
    let sort_keys = |row: &[Value], out: &[Value]| -> Result<Vec<Value>> {
        p.order
            .iter()
            .map(|(k, _)| match k {
                SortKey::Output(i) => Ok(out[*i].clone()),
                SortKey::Expr(e) => eval(e, row, params),
            })
            .collect()
    };

    // The rows WHERE lets through go to a consumer (`vector.rs`): the
    // same code for the row executor and the vectorized one, which hands
    // it whole batches and falls back to its rows on any failure.
    let input = |c: &mut dyn Consumer| -> Result<()> {
        if p.vectorized {
            if let Some(cf) = &p.const_filter {
                if truth(eval(cf, &[], params)?)? != Some(true) {
                    return Ok(());
                }
            }
            vector::run(tx, p, params, c)
        } else {
            for_each_input(tx, p, params, &mut |row| c.row(row))
        }
    };

    // Fast path: no aggregation, no sort → stream rows straight to the sink.
    if p.agg.is_none() && !p.sort_needed {
        let mut c = vector::Stream {
            p,
            params,
            sink,
            offset,
            limit,
            skipped: 0,
            sent: 0,
        };
        input(&mut c)?;
        return Ok(c.sent);
    }

    // Materialize the rows that feed the sort (post-aggregation if grouped).
    let mut rows: Vec<Vec<Value>> = Vec::new();
    match &p.agg {
        None => {
            let mut c = vector::Collect(Vec::new());
            input(&mut c)?;
            rows = c.0;
        }
        Some(agg) => {
            let mut c = vector::Aggregate::new(agg, params);
            input(&mut c)?;
            let mut groups = c.groups;
            // An aggregate without GROUP BY always yields one row.
            if groups.is_empty() && agg.group_by.is_empty() {
                groups.push((
                    Vec::new(),
                    agg.aggs.iter().map(|a| AggState::new(a.func)).collect(),
                ));
            }
            for (mut key, states) in groups {
                key.extend(states.into_iter().map(AggState::finish));
                rows.push(key);
            }
        }
    }

    let mut out: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(rows.len());
    for row in &rows {
        if let Some(h) = &p.having {
            if truth(eval(h, row, params)?)? != Some(true) {
                continue;
            }
        }
        let o = project(row)?;
        let k = sort_keys(row, &o)?;
        out.push((k, o));
    }
    if p.sort_needed {
        // Stable sort: rows with equal keys keep scan order.
        out.sort_by(|(a, _), (b, _)| {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                let ord = x.sort_cmp(y);
                let ord = if p.order[i].1 { ord.reverse() } else { ord };
                if ord.is_ne() {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }
    let mut sent = 0;
    for (_, o) in out.into_iter().skip(offset as usize) {
        if limit.is_some_and(|l| sent >= l) {
            break;
        }
        sink(o)?;
        sent += 1;
    }
    Ok(sent)
}

// --------------------------------------------------------------------- writes

fn pkey_name(t: &TableDef) -> String {
    format!("{}_pkey", t.name)
}

fn unique_violation(constraint: &str, detail: String) -> Error {
    Error::sql(
        "23505",
        format!(
            "duplicate key value violates unique constraint \"{constraint}\"\nDETAIL: {detail}"
        ),
    )
}

fn check_not_null(t: &TableDef, row: &[Value]) -> Result<()> {
    for (c, v) in t.columns.iter().zip(row) {
        if c.not_null && v.is_null() {
            return Err(Error::sql(
                "23502",
                format!(
                    "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                    c.name, t.name
                ),
            ));
        }
    }
    Ok(())
}

fn index_prefix(ix: &IndexDef, row: &[Value]) -> Vec<u8> {
    encode_key(ix.columns.iter().map(|&c| &row[c]))
}

fn index_entry(ix: &IndexDef, row: &[Value], pk: &[u8]) -> Vec<u8> {
    let mut k = index_prefix(ix, row);
    k.extend_from_slice(pk);
    k
}

/// Does a unique index already hold these column values (for another row)?
fn unique_conflict<T: PageRead>(tx: &T, ix: &IndexDef, row: &[Value]) -> Result<bool> {
    // SQL: NULLs are never equal, so a NULL never conflicts.
    if !ix.unique || ix.columns.iter().any(|&c| row[c].is_null()) {
        return Ok(false);
    }
    let prefix = index_prefix(ix, row);
    let hi = prefix_successor(&prefix);
    let mut it = BTree::open(ix.root).range(
        tx,
        Bound::Included(&prefix),
        hi.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
    )?;
    Ok(it.next().transpose()?.is_some())
}

fn describe_key(t: &TableDef, cols: &[usize], row: &[Value]) -> String {
    let names: Vec<&str> = cols.iter().map(|&c| t.columns[c].name.as_str()).collect();
    let vals: Vec<String> = cols
        .iter()
        .map(|&c| row[c].to_pg_text().unwrap_or_else(|| "null".into()))
        .collect();
    format!(
        "Key ({})=({}) already exists.",
        names.join(", "),
        vals.join(", ")
    )
}

fn primary_key(t: &mut TableDef, row: &[Value]) -> Vec<u8> {
    if t.pk.is_empty() {
        let id = t.next_rowid;
        t.next_rowid += 1;
        encode_key([&Value::Int(id as i64)])
    } else {
        encode_key(t.pk.iter().map(|&c| &row[c]))
    }
}

fn returning(exprs: &[BExpr], row: &[Value], params: &Env, sink: &mut Sink) -> Result<()> {
    if !exprs.is_empty() {
        let out = exprs
            .iter()
            .map(|e| eval(e, row, params))
            .collect::<Result<Vec<_>>>()?;
        sink(out)?;
    }
    Ok(())
}

pub fn execute_insert<T: PageWrite>(
    tx: &mut T,
    p: &InsertPlan,
    params: &[Value],
    mut sink: Sink,
) -> Result<u64> {
    let params = &Env::plain(params);
    let mut t = p.table.clone();
    let data = BTree::open(t.root);
    let mut count = 0;
    'rows: for exprs in &p.rows {
        let mut row = Vec::with_capacity(exprs.len());
        for (e, col) in exprs.iter().zip(&t.columns) {
            let v = match e {
                Some(e) => eval(e, &[], params)?,
                None => Value::Null,
            };
            row.push(v.coerce(col.ty)?);
        }
        check_not_null(&t, &row)?;
        let key = primary_key(&mut t, &row);
        if data.get(tx, &key)?.is_some() {
            if p.on_conflict_do_nothing {
                continue;
            }
            return Err(unique_violation(
                &pkey_name(&t),
                describe_key(&t, &t.pk, &row),
            ));
        }
        for ix in &t.indexes {
            if unique_conflict(tx, ix, &row)? {
                if p.on_conflict_do_nothing {
                    continue 'rows;
                }
                return Err(unique_violation(
                    &ix.name,
                    describe_key(&t, &ix.columns, &row),
                ));
            }
        }
        data.insert(tx, &key, &encode_row(&row))?;
        for ix in &t.indexes {
            BTree::open(ix.root).insert(tx, &index_entry(ix, &row, &key), &key)?;
        }
        returning(&p.returning, &row, params, &mut sink)?;
        count += 1;
    }
    if t.pk.is_empty() && t.next_rowid != p.table.next_rowid {
        catalog::put_table(tx, &t)?;
    }
    Ok(count)
}

/// Collect `(primary key, row)` for every row matching the filter.
fn collect_targets<T: PageRead>(
    tx: &T,
    t: &TableDef,
    access: &Access,
    filter: &Option<BExpr>,
    params: &Env,
) -> Result<Vec<(Vec<u8>, Vec<Value>)>> {
    let b = bounds(t, access, &[], params)?;
    let mut out = Vec::new();
    iterate(tx, t, access, &b, &mut |k, row| {
        let keep = match filter {
            Some(f) => truth(eval(f, &row, params)?)? == Some(true),
            None => true,
        };
        if keep {
            out.push((k, row));
        }
        Ok(true)
    })?;
    Ok(out)
}

pub fn execute_update<T: PageWrite>(
    tx: &mut T,
    p: &UpdatePlan,
    params: &[Value],
    mut sink: Sink,
) -> Result<u64> {
    let params = &Env::plain(params);
    let t = &p.table;
    let data = BTree::open(t.root);
    let targets = collect_targets(tx, t, &p.access, &p.filter, params)?;
    let count = targets.len() as u64;
    for (old_key, old) in targets {
        let mut new = old.clone();
        for (i, e) in &p.assignments {
            new[*i] = eval(e, &old, params)?.coerce(t.columns[*i].ty)?;
        }
        check_not_null(t, &new)?;
        let new_key = if t.pk.is_empty() {
            old_key.clone()
        } else {
            encode_key(t.pk.iter().map(|&c| &new[c]))
        };
        if new_key != old_key {
            if data.get(tx, &new_key)?.is_some() {
                return Err(unique_violation(
                    &pkey_name(t),
                    describe_key(t, &t.pk, &new),
                ));
            }
            data.delete(tx, &old_key)?;
        }
        for ix in &t.indexes {
            let old_entry = index_entry(ix, &old, &old_key);
            let new_entry = index_entry(ix, &new, &new_key);
            if old_entry != new_entry {
                let tree = BTree::open(ix.root);
                tree.delete(tx, &old_entry)?;
                if unique_conflict(tx, ix, &new)? {
                    return Err(unique_violation(
                        &ix.name,
                        describe_key(t, &ix.columns, &new),
                    ));
                }
                tree.insert(tx, &new_entry, &new_key)?;
            }
        }
        data.insert(tx, &new_key, &encode_row(&new))?;
        returning(&p.returning, &new, params, &mut sink)?;
    }
    Ok(count)
}

pub fn execute_delete<T: PageWrite>(
    tx: &mut T,
    p: &DeletePlan,
    params: &[Value],
    mut sink: Sink,
) -> Result<u64> {
    let params = &Env::plain(params);
    let t = &p.table;
    let data = BTree::open(t.root);
    let targets = collect_targets(tx, t, &p.access, &p.filter, params)?;
    let count = targets.len() as u64;
    for (key, row) in targets {
        data.delete(tx, &key)?;
        for ix in &t.indexes {
            BTree::open(ix.root).delete(tx, &index_entry(ix, &row, &key))?;
        }
        returning(&p.returning, &row, params, &mut sink)?;
    }
    Ok(count)
}

// ------------------------------------------------------------------------ DDL

pub fn create_table<T: PageWrite>(tx: &mut T, def: &TableDef, if_not_exists: bool) -> Result<()> {
    if catalog::get_table(tx, &def.name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::sql(
            "42P07",
            format!("relation \"{}\" already exists", def.name),
        ));
    }
    let mut def = def.clone();
    def.root = BTree::create(tx)?.root();
    catalog::put_table(tx, &def)
}

pub fn create_index<T: PageWrite>(
    tx: &mut T,
    table: &str,
    name: &str,
    columns: &[usize],
    unique: bool,
    if_not_exists: bool,
) -> Result<()> {
    if catalog::index_exists(tx, name)? || catalog::get_table(tx, name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::sql(
            "42P07",
            format!("relation \"{name}\" already exists"),
        ));
    }
    let mut t = catalog::require_table(tx, table)?;
    let ix = IndexDef {
        name: name.to_string(),
        columns: columns.to_vec(),
        unique,
        root: BTree::create(tx)?.root(),
    };
    // Backfill from existing rows (collected first: we cannot write to the
    // transaction while iterating over it).
    let rows = collect_targets(tx, &t, &Access::FullScan, &None, &Env::plain(&[]))?;
    let tree = BTree::open(ix.root);
    for (pk, row) in rows {
        if unique_conflict(tx, &ix, &row)? {
            return Err(Error::sql(
                "23505",
                format!(
                    "could not create unique index \"{name}\"\nDETAIL: {}",
                    describe_key(&t, &ix.columns, &row).replace("already exists", "is duplicated")
                ),
            ));
        }
        tree.insert(tx, &index_entry(&ix, &row, &pk), &pk)?;
    }
    t.indexes.push(ix);
    catalog::put_table(tx, &t)?;
    catalog::register_index(tx, name, table)
}

/// `ANALYZE t`: one full scan into a `stats::Collector`, which keeps exact
/// counts and a bounded sample (memory stays O(SAMPLE_ROWS), whatever the
/// table size). Seeded by the table's root page: the same rows give the
/// same statistics on every run.
pub fn analyze<T: PageWrite>(tx: &mut T, t: &TableDef) -> Result<()> {
    let mut c = Collector::new(t.columns.len(), t.root as u64);
    let b = bounds(t, &Access::FullScan, &[], &Env::plain(&[]))?;
    iterate(tx, t, &Access::FullScan, &b, &mut |_, row| {
        c.add(row);
        Ok(true)
    })?;
    let mut stats = c.finish();
    stats.pages = BTree::open(t.root).leaf_pages(tx)?;
    catalog::put_stats(tx, &t.name, &stats)
}

pub fn drop_table<T: PageWrite>(tx: &mut T, name: &str, if_exists: bool) -> Result<()> {
    match catalog::get_table(tx, name)? {
        Some(t) => catalog::drop_table(tx, &t),
        None if if_exists => Ok(()),
        None => Err(Error::sql(
            "42P01",
            format!("table \"{name}\" does not exist"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::like;

    #[test]
    fn like_patterns() {
        let m = |s: &str, p: &str| like(s.as_bytes(), p.as_bytes());
        assert!(m("hello", "h%o"));
        assert!(m("hello", "%"));
        assert!(m("", "%"));
        assert!(m("hello", "_ello"));
        assert!(!m("hello", "_llo"));
        assert!(m("a%b", "a\\%b"));
        assert!(!m("axb", "a\\%b"));
        assert!(m("mississippi", "%iss%ppi"));
        assert!(!m("abc", "abcd"));
        assert!(m("tiền", "ti_n"));
    }
}
