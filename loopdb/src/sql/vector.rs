//! Vectorized execution (docs/loopdb/22-vectorized.md): a single-table
//! SELECT runs on batches of up to `BATCH` rows held as typed columns,
//! instead of one `Vec<Value>` per row through the expression tree.
//!
//! * The scan decodes rows straight into columns, only the columns the
//!   query reads.
//! * Each WHERE conjunct is evaluated over the whole batch and the batch
//!   is compacted to the rows that pass, so later conjuncts and the
//!   outputs only see those.
//! * Integer arithmetic, comparisons and AND/OR/NOT have typed loops;
//!   everything else (text, LIKE, functions, mixed types) goes through
//!   the row executor's own functions, one element at a time, so the
//!   semantics are the same by construction.
//!
//! **Exactly the row executor's result, errors included.** A batch is
//! pure computation until it is committed. If anything in it fails (an
//! overflow, a division by zero, a non-boolean condition), the batch is
//! run again one row at a time through the row executor's logic, in row
//! order. So the error is the one the row executor raises first, and
//! none is raised that the row executor would not reach: `x <> 0 AND
//! 10 / x > 1` (AND short-circuits per row), a LIMIT reached before the
//! failing row, an OFFSET row that is never projected.

use std::borrow::Cow;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

use super::ast::{BinOp, JoinKind};
use super::exec::{self, AggState, Sink};
use super::plan::{visit_cols, AggFunc, AggPlan, BExpr, JoinMethod, SelectPlan, Source};
use super::value::{DataType, Reader, Value};
use crate::error::{Error, Result};
use crate::store::PageRead;

/// Rows per batch: large enough that per-batch work (dispatch on the
/// expression tree, allocation) is small per row, small enough that a
/// batch's columns stay in the CPU cache (1,024 × 8 bytes per column).
pub const BATCH: usize = 1024;
/// The first batch is this small and each next one twice as large, up to
/// `BATCH`: `LIMIT 10` reads tens of rows, not a thousand.
const FIRST_BATCH: usize = 16;

/// Whether `p` can run vectorized: one table, no join.
pub(super) fn supports(p: &SelectPlan) -> bool {
    let [s] = p.sources.as_slice() else {
        return false;
    };
    s.kind == JoinKind::Inner
        && matches!(s.method, JoinMethod::NestedLoop)
        // HAVING without aggregation is checked per input row.
        && (p.having.is_none() || p.agg.is_some())
}

// ------------------------------------------------------------------ columns

/// One column of a batch.
#[derive(Debug, Clone)]
pub(super) enum Col {
    /// Values and NULL flags (`v[i]` is meaningless where `null[i]`).
    Int(Vec<i64>, Vec<bool>),
    Bool(Vec<bool>, Vec<bool>),
    /// Text: all strings in one buffer, `ends[i]` where string `i` ends
    /// (it starts where `i - 1` ends), and NULL flags. One allocation per
    /// batch instead of one per value.
    Text(String, Vec<u32>, Vec<bool>),
    /// Anything else (mixed types): the row executor's values.
    Val(Vec<Value>),
}

/// `v` into `h`, element by element; the same for a `Value` and for a
/// column element (`V::hash_key`), so groups are found without building
/// their key.
fn hash_value(v: &Value, h: &mut impl Hasher) {
    match v {
        Value::Null => h.write_u8(0),
        Value::Int(x) => {
            h.write_u8(1);
            h.write_i64(*x);
        }
        Value::Bool(b) => {
            h.write_u8(2);
            h.write_u8(*b as u8);
        }
        Value::Text(t) => hash_text(t, h),
    }
}

fn hash_text(t: &str, h: &mut impl Hasher) {
    h.write_u8(3);
    h.write(t.as_bytes());
    h.write_u8(0xff);
}

impl Col {
    fn get(&self, i: usize) -> Value {
        match self {
            Col::Int(v, n) => {
                if n[i] {
                    Value::Null
                } else {
                    Value::Int(v[i])
                }
            }
            Col::Bool(v, n) => {
                if n[i] {
                    Value::Null
                } else {
                    Value::Bool(v[i])
                }
            }
            Col::Text(..) => self
                .text(i)
                .map_or(Value::Null, |t| Value::Text(t.to_owned())),
            Col::Val(v) => v[i].clone(),
        }
    }

    /// String `i` of a text column; `None` if NULL.
    fn text(&self, i: usize) -> Option<&str> {
        let Col::Text(buf, ends, nl) = self else {
            unreachable!("text of a non-text column")
        };
        if nl[i] {
            return None;
        }
        let start = if i == 0 { 0 } else { ends[i - 1] as usize };
        Some(&buf[start..ends[i] as usize])
    }

    fn is_null(&self, i: usize) -> bool {
        match self {
            Col::Int(_, nl) | Col::Bool(_, nl) | Col::Text(_, _, nl) => nl[i],
            Col::Val(v) => v[i].is_null(),
        }
    }

    fn gather(&self, keep: &[usize]) -> Col {
        match self {
            Col::Int(v, n) => Col::Int(
                keep.iter().map(|&i| v[i]).collect(),
                keep.iter().map(|&i| n[i]).collect(),
            ),
            Col::Bool(v, n) => Col::Bool(
                keep.iter().map(|&i| v[i]).collect(),
                keep.iter().map(|&i| n[i]).collect(),
            ),
            Col::Text(..) => {
                let mut t = TextBuilder::default();
                for &i in keep {
                    t.push(self.text(i));
                }
                t.finish()
            }
            Col::Val(v) => Col::Val(keep.iter().map(|&i| v[i].clone()).collect()),
        }
    }
}

#[derive(Default)]
struct TextBuilder {
    buf: String,
    ends: Vec<u32>,
    null: Vec<bool>,
}

impl TextBuilder {
    fn push(&mut self, t: Option<&str>) {
        if let Some(t) = t {
            self.buf.push_str(t);
        }
        self.ends.push(self.buf.len() as u32);
        self.null.push(t.is_none());
    }

    fn finish(self) -> Col {
        Col::Text(self.buf, self.ends, self.null)
    }
}

/// A value of an expression over a batch: the same for every row (no
/// column in it), or one per row.
enum V<'a> {
    S(Value),
    C(Cow<'a, Col>),
}

impl V<'_> {
    /// Element `i` into `h`, as `hash_value` hashes it as a `Value`.
    fn hash_key(&self, i: usize, h: &mut impl Hasher) {
        match self {
            V::S(v) => hash_value(v, h),
            V::C(c) => match c.as_ref() {
                Col::Val(vs) => hash_value(&vs[i], h),
                c @ Col::Text(..) => match c.text(i) {
                    Some(t) => hash_text(t, h),
                    None => h.write_u8(0),
                },
                c => hash_value(&c.get(i), h),
            },
        }
    }

    /// Element `i` equals `v` (as `Value`'s `==`: NULL equals NULL).
    fn eq_key(&self, i: usize, v: &Value) -> bool {
        match self {
            V::S(x) => x == v,
            V::C(c) => match c.as_ref() {
                Col::Val(vs) => vs[i] == *v,
                c @ Col::Text(..) => match (c.text(i), v) {
                    (Some(t), Value::Text(u)) => t == u,
                    (None, Value::Null) => true,
                    _ => false,
                },
                c => c.get(i) == *v,
            },
        }
    }

    /// Strings, if this is a text column or a text/NULL scalar.
    fn texts(&self) -> Option<Texts<'_>> {
        match self {
            V::C(c) => match c.as_ref() {
                c @ Col::Text(..) => Some(Texts::Col(c)),
                _ => None,
            },
            V::S(Value::Text(t)) => Some(Texts::Same(Some(t))),
            V::S(Value::Null) => Some(Texts::Same(None)),
            V::S(_) => None,
        }
    }

    fn at(&self, i: usize) -> Value {
        match self {
            V::S(v) => v.clone(),
            V::C(c) => c.get(i),
        }
    }

    /// Integers, if this is an integer column or an integer/NULL scalar:
    /// `(value, is_null)` per row.
    fn ints(&self) -> Option<Ints<'_>> {
        match self {
            V::C(c) => match c.as_ref() {
                Col::Int(v, nl) => Some(Ints::Col(v, nl)),
                _ => None,
            },
            V::S(Value::Int(x)) => Some(Ints::Same(*x, false)),
            V::S(Value::Null) => Some(Ints::Same(0, true)),
            V::S(_) => None,
        }
    }

    /// Truth values, if this is a boolean column or a boolean/NULL scalar.
    fn bools(&self) -> Option<Bools<'_>> {
        match self {
            V::C(c) => match c.as_ref() {
                Col::Bool(v, nl) => Some(Bools::Col(v, nl)),
                _ => None,
            },
            V::S(Value::Bool(b)) => Some(Bools::Same(Some(*b))),
            V::S(Value::Null) => Some(Bools::Same(None)),
            V::S(_) => None,
        }
    }
}

enum Ints<'a> {
    Col(&'a [i64], &'a [bool]),
    Same(i64, bool),
}

impl Ints<'_> {
    #[inline]
    fn at(&self, i: usize) -> (i64, bool) {
        match self {
            Ints::Col(v, n) => (v[i], n[i]),
            Ints::Same(x, n) => (*x, *n),
        }
    }
}

enum Texts<'a> {
    Col(&'a Col),
    Same(Option<&'a str>),
}

impl Texts<'_> {
    #[inline]
    fn at(&self, i: usize) -> Option<&str> {
        match self {
            Texts::Col(c) => c.text(i),
            Texts::Same(t) => *t,
        }
    }
}

enum Bools<'a> {
    Col(&'a [bool], &'a [bool]),
    Same(Option<bool>),
}

impl Bools<'_> {
    #[inline]
    fn at(&self, i: usize) -> Option<bool> {
        match self {
            Bools::Col(v, n) => (!n[i]).then_some(v[i]),
            Bools::Same(b) => *b,
        }
    }
}

/// Up to `BATCH` rows of one table, as columns. Only the columns the
/// query reads are present.
#[derive(Debug, Clone)]
pub(super) struct Batch {
    pub n: usize,
    cols: Vec<Option<Col>>,
}

impl Batch {
    fn gather(&self, keep: &[usize]) -> Batch {
        Batch {
            n: keep.len(),
            cols: self
                .cols
                .iter()
                .map(|c| c.as_ref().map(|c| c.gather(keep)))
                .collect(),
        }
    }

    /// Row `i` as the row executor sees it (columns not read are NULL).
    pub fn row_into(&self, i: usize, row: &mut [Value]) {
        for (slot, c) in row.iter_mut().zip(&self.cols) {
            if let Some(c) = c {
                *slot = c.get(i);
            }
        }
    }

    /// Column `c` of row `i`; NULL for a column not decoded.
    pub fn value(&self, c: usize, i: usize) -> Value {
        self.cols[c].as_ref().map_or(Value::Null, |col| col.get(i))
    }

    fn col(&self, i: usize) -> &Col {
        self.cols[i]
            .as_ref()
            .expect("every column an expression reads is decoded")
    }
}

/// Builds a batch while the scan decodes rows into it.
struct Builder {
    n: usize,
    /// Position of the table's first column in the combined row.
    offset: usize,
    cols: Vec<Option<Col>>,
}

impl Builder {
    /// `needed` covers the combined row (`width` columns); the table's
    /// columns start at `offset`.
    fn new(types: &[DataType], needed: &[bool], offset: usize) -> Builder {
        let mut cols: Vec<Option<Col>> = (0..needed.len()).map(|_| None).collect();
        for (i, t) in types.iter().enumerate() {
            cols[offset + i] = needed[offset + i].then(|| match t {
                DataType::Int => Col::Int(Vec::with_capacity(BATCH), Vec::with_capacity(BATCH)),
                DataType::Bool => Col::Bool(Vec::new(), Vec::new()),
                DataType::Text => Col::Text(
                    String::new(),
                    Vec::with_capacity(BATCH),
                    Vec::with_capacity(BATCH),
                ),
            });
        }
        Builder { n: 0, offset, cols }
    }

    /// Decode one encoded row (the format of `value::encode_row`) into the
    /// columns. Text the query does not read is checked but not copied.
    fn push(&mut self, bytes: &[u8], types: &[DataType]) -> Result<()> {
        let mut r = Reader::new(bytes);
        let n = r.u16()? as usize;
        if n != types.len() {
            return Err(Error::Corrupt(format!(
                "row has {n} columns, schema has {}",
                types.len()
            )));
        }
        let bitmap = r.take(n.div_ceil(8))?;
        for (i, ty) in types.iter().enumerate() {
            let null = bitmap[i / 8] & (1 << (i % 8)) != 0;
            let col = self.cols[self.offset + i].as_mut();
            match ty {
                DataType::Int => {
                    let x = if null { 0 } else { r.u64()? as i64 };
                    if let Some(Col::Int(v, nl)) = col {
                        v.push(x);
                        nl.push(null);
                    }
                }
                DataType::Bool => {
                    let x = !null && r.u8()? != 0;
                    if let Some(Col::Bool(v, nl)) = col {
                        v.push(x);
                        nl.push(null);
                    }
                }
                DataType::Text => {
                    let v = if null {
                        None
                    } else {
                        let len = r.u32()? as usize;
                        let s = std::str::from_utf8(r.take(len)?)
                            .map_err(|_| Error::Corrupt("invalid UTF-8 in row".into()))?;
                        Some(s)
                    };
                    if let Some(Col::Text(buf, ends, nl)) = col {
                        buf.push_str(v.unwrap_or(""));
                        ends.push(buf.len() as u32);
                        nl.push(v.is_none());
                    }
                }
            }
        }
        self.n += 1;
        Ok(())
    }

    fn take(&mut self) -> Batch {
        let cols = self
            .cols
            .iter_mut()
            .map(|c| {
                c.as_mut().map(|c| match c {
                    Col::Int(v, n) => Col::Int(std::mem::take(v), std::mem::take(n)),
                    Col::Bool(v, n) => Col::Bool(std::mem::take(v), std::mem::take(n)),
                    Col::Text(b, e, n) => {
                        Col::Text(std::mem::take(b), std::mem::take(e), std::mem::take(n))
                    }
                    Col::Val(v) => Col::Val(std::mem::take(v)),
                })
            })
            .collect();
        let n = std::mem::replace(&mut self.n, 0);
        Batch { n, cols }
    }
}

// -------------------------------------------------------------- expressions

fn has_cols(e: &BExpr) -> bool {
    let mut any = false;
    visit_cols(e, &mut |_| any = true);
    any
}

/// `e` over every row of `b`. Fails where the row executor would fail on
/// some row (the caller then runs the batch row by row).
fn eval<'a>(e: &BExpr, b: &'a Batch, params: &[Value]) -> Result<V<'a>> {
    if !has_cols(e) {
        return Ok(V::S(exec::eval(e, &[], params)?));
    }
    let n = b.n;
    Ok(match e {
        BExpr::Col(i) => V::C(Cow::Borrowed(b.col(*i))),
        BExpr::Neg(x) => {
            let x = eval(x, b, params)?;
            match x.ints() {
                Some(xs) => {
                    let (mut v, mut nl) = (Vec::with_capacity(n), Vec::with_capacity(n));
                    for i in 0..n {
                        let (a, null) = xs.at(i);
                        v.push(if null {
                            0
                        } else {
                            a.checked_neg().ok_or_else(exec::overflow)?
                        });
                        nl.push(null);
                    }
                    V::C(Cow::Owned(Col::Int(v, nl)))
                }
                None => per_element(n, |i| match x.at(i) {
                    Value::Null => Ok(Value::Null),
                    v => Ok(Value::Int(
                        exec::as_int(v)?.checked_neg().ok_or_else(exec::overflow)?,
                    )),
                })?,
            }
        }
        BExpr::Not(x) => {
            let x = eval(x, b, params)?;
            match x.bools() {
                Some(xs) => bool_col(n, |i| xs.at(i).map(|v| !v)),
                None => per_element(n, |i| {
                    Ok(exec::truth(x.at(i))?.map_or(Value::Null, |v| Value::Bool(!v)))
                })?,
            }
        }
        BExpr::IsNull(x, negated) => {
            let x = eval(x, b, params)?;
            let nulls: Vec<bool> = match &x {
                V::C(c) => (0..n).map(|i| c.is_null(i)).collect(),
                V::S(v) => vec![v.is_null(); n],
            };
            V::C(Cow::Owned(Col::Bool(
                nulls.into_iter().map(|x| x != *negated).collect(),
                vec![false; n],
            )))
        }
        BExpr::Bin(op @ (BinOp::And | BinOp::Or), l, r) => {
            let (l, r) = (eval(l, b, params)?, eval(r, b, params)?);
            let and = *op == BinOp::And;
            // Three-valued logic, as `exec::eval` (the row executor
            // short-circuits; a failure there makes the whole batch run
            // row by row anyway).
            let combine = |a: Option<bool>, c: Option<bool>| {
                if and {
                    match (a, c) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    }
                } else {
                    match (a, c) {
                        (Some(true), _) | (_, Some(true)) => Some(true),
                        (Some(false), Some(false)) => Some(false),
                        _ => None,
                    }
                }
            };
            match (l.bools(), r.bools()) {
                (Some(ls), Some(rs)) => bool_col(n, |i| combine(ls.at(i), rs.at(i))),
                _ => per_element(n, |i| {
                    let a = exec::truth(l.at(i))?;
                    let c = exec::truth(r.at(i))?;
                    Ok(combine(a, c).map_or(Value::Null, Value::Bool))
                })?,
            }
        }
        BExpr::Bin(op, l, r) => {
            let (l, r) = (eval(l, b, params)?, eval(r, b, params)?);
            match (l.ints(), r.ints()) {
                (Some(ls), Some(rs)) if *op != BinOp::Concat => int_binary(*op, n, &ls, &rs)?,
                _ => match (l.texts(), r.texts()) {
                    // Text with text: compared as `exec::compare` does
                    // (byte order), without copying the strings.
                    (Some(ls), Some(rs)) if op.is_comparison() => bool_col(n, |i| {
                        let (a, c) = (ls.at(i)?, rs.at(i)?);
                        Some(compare_test(*op, a.cmp(c)))
                    }),
                    _ => per_element(n, |i| exec::binary(*op, l.at(i), r.at(i)))?,
                },
            }
        }
        BExpr::Like(x, p, negated) => {
            let (x, p) = (eval(x, b, params)?, eval(p, b, params)?);
            if let (Some(xs), Some(ps)) = (x.texts(), p.texts()) {
                return Ok(bool_col(n, |i| {
                    let (s, p) = (xs.at(i)?, ps.at(i)?);
                    Some(exec::like(s.as_bytes(), p.as_bytes()) != *negated)
                }));
            }
            per_element(n, |i| {
                Ok(match (x.at(i), p.at(i)) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (s, p) => {
                        let s = exec::as_text(s);
                        let p = exec::as_text(p);
                        Value::Bool(exec::like(s.as_bytes(), p.as_bytes()) != *negated)
                    }
                })
            })?
        }
        // IN lists, functions, casts: the row executor, row by row.
        _ => {
            let width = b.cols.len();
            let mut row = vec![Value::Null; width];
            per_element(n, |i| {
                b.row_into(i, &mut row);
                exec::eval(e, &row, params)
            })?
        }
    })
}

fn bool_col<'a>(n: usize, f: impl Fn(usize) -> Option<bool>) -> V<'a> {
    let (mut v, mut nl) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for i in 0..n {
        let x = f(i);
        v.push(x.unwrap_or(false));
        nl.push(x.is_none());
    }
    V::C(Cow::Owned(Col::Bool(v, nl)))
}

/// A column from one value per row; typed when the values allow.
fn per_element<'a>(n: usize, mut f: impl FnMut(usize) -> Result<Value>) -> Result<V<'a>> {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(f(i)?);
    }
    Ok(V::C(Cow::Owned(typed(out))))
}

/// `Col::Int`/`Col::Bool` if every value is of that type or NULL, so the
/// next operator can take its typed loop.
fn typed(vals: Vec<Value>) -> Col {
    if vals
        .iter()
        .all(|v| matches!(v, Value::Int(_) | Value::Null))
        && vals.iter().any(|v| !v.is_null())
    {
        let nl = vals.iter().map(Value::is_null).collect();
        let v = vals
            .iter()
            .map(|v| if let Value::Int(x) = v { *x } else { 0 })
            .collect();
        return Col::Int(v, nl);
    }
    if vals
        .iter()
        .all(|v| matches!(v, Value::Bool(_) | Value::Null))
        && vals.iter().any(|v| !v.is_null())
    {
        let nl = vals.iter().map(Value::is_null).collect();
        let v = vals
            .iter()
            .map(|v| matches!(v, Value::Bool(true)))
            .collect();
        return Col::Bool(v, nl);
    }
    if vals
        .iter()
        .all(|v| matches!(v, Value::Text(_) | Value::Null))
        && vals.iter().any(|v| !v.is_null())
    {
        let mut t = TextBuilder::default();
        for v in &vals {
            t.push(match v {
                Value::Text(s) => Some(s),
                _ => None,
            });
        }
        return t.finish();
    }
    Col::Val(vals)
}

/// Comparison `op` given the ordering of its operands, as `exec::binary`.
fn compare_test(op: BinOp, o: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering::*;
    match op {
        BinOp::Eq => o == Equal,
        BinOp::NotEq => o != Equal,
        BinOp::Lt => o == Less,
        BinOp::LtEq => o != Greater,
        BinOp::Gt => o == Greater,
        BinOp::GtEq => o != Less,
        _ => unreachable!("{op:?} is not a comparison"),
    }
}

/// Integer `op` on two integer operands, as `exec::binary`: NULL in,
/// NULL out; overflow and division by zero are errors.
fn int_binary<'a>(op: BinOp, n: usize, l: &Ints, r: &Ints) -> Result<V<'a>> {
    if op.is_comparison() {
        return Ok(bool_col(n, |i| {
            let ((a, an), (c, cn)) = (l.at(i), r.at(i));
            (!an && !cn).then(|| compare_test(op, a.cmp(&c)))
        }));
    }
    let (mut v, mut nl) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for i in 0..n {
        let ((x, xn), (y, yn)) = (l.at(i), r.at(i));
        if xn || yn {
            v.push(0);
            nl.push(true);
            continue;
        }
        let z = match op {
            BinOp::Add => x.checked_add(y),
            BinOp::Sub => x.checked_sub(y),
            BinOp::Mul => x.checked_mul(y),
            BinOp::Div | BinOp::Mod => {
                if y == 0 {
                    return Err(Error::sql("22012", "division by zero"));
                }
                if op == BinOp::Div {
                    x.checked_div(y)
                } else {
                    x.checked_rem(y)
                }
            }
            _ => unreachable!("{op:?} on integers"),
        };
        v.push(z.ok_or_else(exec::overflow)?);
        nl.push(false);
    }
    Ok(V::C(Cow::Owned(Col::Int(v, nl))))
}

/// The rows of `b` for which `c` is TRUE.
fn passing(c: &BExpr, b: &Batch, params: &[Value]) -> Result<Vec<usize>> {
    let v = eval(c, b, params)?;
    if let Some(bs) = v.bools() {
        return Ok((0..b.n).filter(|&i| bs.at(i) == Some(true)).collect());
    }
    let mut keep = Vec::new();
    for i in 0..b.n {
        if exec::truth(v.at(i))? == Some(true) {
            keep.push(i);
        }
    }
    Ok(keep)
}

// ---------------------------------------------------------------- consumers

/// What happens to the rows the scan and WHERE let through.
pub(super) trait Consumer {
    /// One row, exactly as the row executor handles it; `false` to stop.
    fn row(&mut self, row: &[Value]) -> Result<bool>;

    /// A batch. The default runs its rows one by one.
    fn batch(&mut self, b: &Batch, width: usize) -> Result<bool> {
        rows(self, b, width)
    }
}

/// The rows of `b`, one by one, through `c.row`.
fn rows<C: Consumer + ?Sized>(c: &mut C, b: &Batch, width: usize) -> Result<bool> {
    let mut row = vec![Value::Null; width];
    for i in 0..b.n {
        b.row_into(i, &mut row);
        if !c.row(&row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Rows straight to the client (no aggregate, no sort): OFFSET, LIMIT.
pub(super) struct Stream<'a, 'b> {
    pub p: &'a SelectPlan,
    pub params: &'a [Value],
    pub sink: Sink<'b>,
    pub offset: u64,
    pub limit: Option<u64>,
    pub skipped: u64,
    pub sent: u64,
}

impl Consumer for Stream<'_, '_> {
    fn row(&mut self, row: &[Value]) -> Result<bool> {
        if let Some(h) = &self.p.having {
            if exec::truth(exec::eval(h, row, self.params)?)? != Some(true) {
                return Ok(true);
            }
        }
        if self.skipped < self.offset {
            self.skipped += 1;
            return Ok(true);
        }
        let out = self
            .p
            .outputs
            .iter()
            .map(|e| exec::eval(e, row, self.params))
            .collect::<Result<Vec<_>>>()?;
        (self.sink)(out)?;
        self.sent += 1;
        Ok(self.limit.is_none_or(|l| self.sent < l))
    }

    fn batch(&mut self, b: &Batch, width: usize) -> Result<bool> {
        // Rows OFFSET skips are never projected: start after them.
        let skip = ((self.offset - self.skipped) as usize).min(b.n);
        let b = if skip == 0 {
            Cow::Borrowed(b)
        } else {
            Cow::Owned(b.gather(&(skip..b.n).collect::<Vec<_>>()))
        };
        let outs: Result<Vec<V>> = self
            .p
            .outputs
            .iter()
            .map(|e| eval(e, &b, self.params))
            .collect();
        let Ok(outs) = outs else {
            // Some row fails: the row executor's order decides which, and
            // whether LIMIT stops first.
            self.skipped += skip as u64;
            return rows(self, &b, width);
        };
        self.skipped += skip as u64;
        for i in 0..b.n {
            (self.sink)(outs.iter().map(|o| o.at(i)).collect())?;
            self.sent += 1;
            if self.limit.is_some_and(|l| self.sent >= l) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Every row, kept for a sort.
pub(super) struct Collect(pub Vec<Vec<Value>>);

impl Consumer for Collect {
    fn row(&mut self, row: &[Value]) -> Result<bool> {
        self.0.push(row.to_vec());
        Ok(true)
    }
}

/// GROUP BY and aggregates. Groups are numbered in the order their first
/// row arrives, as in the row executor.
pub(super) struct Aggregate<'a> {
    pub agg: &'a AggPlan,
    pub params: &'a [Value],
    pub groups: Vec<(Vec<Value>, Vec<AggState>)>,
    index: HashMap<Vec<Value>, usize>,
    /// Group ids by key hash, for batches: looked up without building a
    /// key per row.
    by_hash: HashMap<u64, Vec<usize>>,
    hasher: RandomState,
}

impl<'a> Aggregate<'a> {
    pub fn new(agg: &'a AggPlan, params: &'a [Value]) -> Aggregate<'a> {
        Aggregate {
            agg,
            params,
            groups: Vec::new(),
            index: HashMap::new(),
            by_hash: HashMap::new(),
            hasher: RandomState::new(),
        }
    }

    fn new_group(&mut self, key: Vec<Value>) -> usize {
        let g = self.groups.len();
        // Element by element, as `group_of` hashes.
        let mut h = self.hasher.build_hasher();
        for v in &key {
            hash_value(v, &mut h);
        }
        self.by_hash.entry(h.finish()).or_default().push(g);
        self.index.insert(key.clone(), g);
        self.groups.push((
            key,
            self.agg
                .aggs
                .iter()
                .map(|a| AggState::new(a.func))
                .collect(),
        ));
        g
    }

    /// The group of row `i` of the key columns, created if new.
    /// Hashed and compared in place: a key is built (and its text
    /// copied) only for a new group.
    fn group_of(&mut self, keys: &[V], i: usize) -> usize {
        let mut h = self.hasher.build_hasher();
        for k in keys {
            k.hash_key(i, &mut h);
        }
        if let Some(gs) = self.by_hash.get(&h.finish()) {
            let same = |g: usize| {
                let key = &self.groups[g].0;
                keys.iter().zip(key).all(|(k, v)| k.eq_key(i, v))
            };
            if let Some(&g) = gs.iter().find(|&&g| same(g)) {
                return g;
            }
        }
        self.new_group(keys.iter().map(|k| k.at(i)).collect())
    }
}

impl Consumer for Aggregate<'_> {
    fn row(&mut self, row: &[Value]) -> Result<bool> {
        let key = self
            .agg
            .group_by
            .iter()
            .map(|g| exec::eval(g, row, self.params))
            .collect::<Result<Vec<_>>>()?;
        let g = match self.index.get(&key) {
            Some(&g) => g,
            None => self.new_group(key),
        };
        let agg = self.agg;
        for (st, a) in self.groups[g].1.iter_mut().zip(&agg.aggs) {
            st.update(a, row, self.params)?;
        }
        Ok(true)
    }

    fn batch(&mut self, b: &Batch, width: usize) -> Result<bool> {
        let n = b.n;
        let agg = self.agg;
        let keys: Result<Vec<V>> = agg
            .group_by
            .iter()
            .map(|e| eval(e, b, self.params))
            .collect();
        let args: Result<Vec<Option<V>>> = agg
            .aggs
            .iter()
            .map(|a| a.arg.as_ref().map(|e| eval(e, b, self.params)).transpose())
            .collect();
        let (Ok(keys), Ok(args)) = (keys, args) else {
            return rows(self, b, width);
        };
        // Group of each row (one group without GROUP BY).
        let gi: Vec<usize> = if keys.is_empty() {
            let g = match self.groups.first() {
                Some(_) => 0,
                None => self.new_group(Vec::new()),
            };
            vec![g; n]
        } else {
            (0..n).map(|i| self.group_of(&keys, i)).collect()
        };
        // Aggregate by aggregate. Only `sum` can fail (overflow, or a
        // value that is not an integer); with integer arguments every
        // failure is an overflow, the same error in any order. Otherwise
        // row by row, the row executor's order.
        let by_column =
            agg.aggs.iter().zip(&args).all(|(a, v)| {
                a.func != AggFunc::Sum || v.as_ref().is_some_and(|v| v.ints().is_some())
            });
        if !by_column {
            for (i, &g) in gi.iter().enumerate() {
                for (k, st) in self.groups[g].1.iter_mut().enumerate() {
                    st.add(args[k].as_ref().map_or(Value::Bool(true), |v| v.at(i)))?;
                }
            }
            return Ok(true);
        }
        for (k, a) in agg.aggs.iter().enumerate() {
            match (&args[k], a.func) {
                (None, _) => {
                    for &g in &gi {
                        if let AggState::Count(c) = &mut self.groups[g].1[k] {
                            *c += 1;
                        }
                    }
                }
                (Some(v), AggFunc::Sum) => {
                    let xs = v.ints().expect("checked");
                    for (i, &g) in gi.iter().enumerate() {
                        let (x, null) = xs.at(i);
                        if null {
                            continue;
                        }
                        if let AggState::Sum(s) = &mut self.groups[g].1[k] {
                            *s = Some(s.unwrap_or(0).checked_add(x).ok_or_else(exec::overflow)?);
                        }
                    }
                }
                (Some(v), AggFunc::Count | AggFunc::CountStar) => {
                    for (i, &g) in gi.iter().enumerate() {
                        let null = match v {
                            V::S(s) => s.is_null(),
                            V::C(c) => c.is_null(i),
                        };
                        if !null {
                            if let AggState::Count(c) = &mut self.groups[g].1[k] {
                                *c += 1;
                            }
                        }
                    }
                }
                (Some(v), _) => {
                    for (i, &g) in gi.iter().enumerate() {
                        self.groups[g].1[k].add(v.at(i))?;
                    }
                }
            }
        }
        Ok(true)
    }
}

// --------------------------------------------------------------------- scan

/// Run the scan and WHERE of `p` (one table, `supports`) in batches,
/// feeding `c`.
pub(super) fn run<T: PageRead>(
    tx: &T,
    p: &SelectPlan,
    params: &[Value],
    c: &mut dyn Consumer,
) -> Result<()> {
    let src = &p.sources[0];
    let conds: Vec<BExpr> = src.on.iter().chain(&src.filters).cloned().collect();
    let bounds = exec::bounds(&src.table, &src.access, &[], params)?;
    let needed = p
        .decode
        .as_deref()
        .expect("vectorized plans decode by column");
    scan(tx, src, &bounds, &conds, needed, params, c)
}

/// Read `src` in `bounds` in batches, keep the rows every one of `conds`
/// (combined-row positions) passes, and feed them to `c`, as rows of
/// `needed.len()` columns with this table's at `src.offset` and only the
/// `needed` ones decoded. The first table of a join and the build side
/// of a hash or merge join are read this way too (`exec.rs`).
pub(super) fn scan<T: PageRead>(
    tx: &T,
    src: &Source,
    bounds: &exec::Bounds,
    conds: &[BExpr],
    needed: &[bool],
    params: &[Value],
    c: &mut dyn Consumer,
) -> Result<()> {
    let types = src.table.types();
    let width = needed.len();
    let mut builder = Builder::new(&types, needed, src.offset);
    let mut size = FIRST_BATCH;
    let mut keep_going = true;
    // One full batch: WHERE, then the consumer.
    let mut flush = |b: Batch| -> Result<bool> {
        let mut cur = Cow::Borrowed(&b);
        for cond in conds {
            match passing(cond, &cur, params) {
                Ok(keep) if keep.len() == cur.n => {}
                Ok(keep) => cur = Cow::Owned(cur.gather(&keep)),
                Err(_) => {
                    // Row by row from the batch as read: each row's
                    // conditions in order, then the consumer, so the first
                    // error (and LIMIT) are the row executor's.
                    let mut row = vec![Value::Null; width];
                    for i in 0..b.n {
                        b.row_into(i, &mut row);
                        if exec::all_true(conds, &row, params)? && !c.row(&row)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
            }
            if cur.n == 0 {
                return Ok(true);
            }
        }
        c.batch(&cur, width)
    };
    exec::iterate_raw(tx, &src.table, &src.access, bounds, &mut |_, bytes| {
        builder.push(bytes, &types)?;
        if builder.n == size {
            size = (size * 2).min(BATCH);
            keep_going = flush(builder.take())?;
        }
        Ok(keep_going)
    })?;
    if keep_going && builder.n > 0 {
        flush(builder.take())?;
    }
    Ok(())
}
