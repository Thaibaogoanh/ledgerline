//! Binder + planner: AST → executable plan.
//!
//! 1. **Bind:** resolve every name against the catalog of the current
//!    snapshot (tables, columns), turn column references into row positions,
//!    infer the types of `$n` parameters from their context.
//! 2. **Plan:** pick an access path per table (full scan, primary-key range
//!    or secondary-index range), push WHERE conjuncts down to the earliest
//!    join level that can evaluate them, decide whether a sort is needed.
//!
//! The full WHERE clause is always re-checked on every candidate row, so the
//! access path only has to return a *superset* of the matching rows. That
//! keeps index selection simple and obviously correct.
//!
//! See docs/loopdb/07-sql-layer.md §4–5.

use std::collections::HashSet;

use super::ast::*;
use super::catalog::{self, TableDef};
use super::cost::{self, PlanEnv};
use super::value::{DataType, Value};
use crate::error::{Error, Result};
use crate::store::PageRead;

// ------------------------------------------------------------------ bound IR

/// A bound expression: names replaced by positions.
#[derive(Debug, Clone, PartialEq)]
pub enum BExpr {
    Const(Value),
    /// Position in the current row.
    Col(usize),
    /// 0-based parameter index (`$1` is `Param(0)`).
    Param(usize),
    Neg(Box<BExpr>),
    Not(Box<BExpr>),
    Bin(BinOp, Box<BExpr>, Box<BExpr>),
    IsNull(Box<BExpr>, bool),
    InList(Box<BExpr>, Vec<BExpr>, bool),
    Like(Box<BExpr>, Box<BExpr>, bool),
    Func(Scalar, Vec<BExpr>),
    Cast(Box<BExpr>, DataType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    Coalesce,
    Lower,
    Upper,
    Length,
    Abs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    CountStar,
    Count,
    Sum,
    Min,
    Max,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agg {
    pub func: AggFunc,
    pub arg: Option<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    /// `None` when the type is unknown (e.g. `SELECT NULL`); sent as text.
    pub ty: Option<DataType>,
}

/// How rows of one table are found.
#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    FullScan,
    /// Range over the primary key (`index: None`) or a secondary index.
    /// `eq` binds a prefix of the key columns; `lower`/`upper` optionally
    /// bound the next key column (`bool` = inclusive).
    Key {
        index: Option<usize>,
        eq: Vec<BExpr>,
        lower: Option<(bool, BExpr)>,
        upper: Option<(bool, BExpr)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub table: TableDef,
    pub alias: String,
    /// Position of this table's first column in the combined row.
    pub offset: usize,
    pub kind: JoinKind,
    pub access: Access,
    /// Conditions checked once this table's columns are in the row:
    /// the ON clause, plus WHERE conjuncts pushed down to this level.
    pub on: Vec<BExpr>,
    pub filters: Vec<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SortKey {
    Output(usize),
    Expr(BExpr),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggPlan {
    pub group_by: Vec<BExpr>,
    pub aggs: Vec<Agg>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectPlan {
    /// Empty for `SELECT` without FROM (one empty input row).
    pub sources: Vec<Source>,
    pub width: usize,
    /// WHERE conjuncts of a query without FROM.
    pub const_filter: Option<BExpr>,
    pub agg: Option<AggPlan>,
    pub having: Option<BExpr>,
    pub outputs: Vec<BExpr>,
    pub columns: Vec<ColumnInfo>,
    pub order: Vec<(SortKey, bool)>,
    /// False when the access path already yields rows in ORDER BY order.
    pub sort_needed: bool,
    pub limit: Option<BExpr>,
    pub offset: Option<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertPlan {
    pub table: TableDef,
    /// One expression per table column (`None` → NULL).
    pub rows: Vec<Vec<Option<BExpr>>>,
    pub on_conflict_do_nothing: bool,
    pub returning: Vec<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePlan {
    pub table: TableDef,
    pub access: Access,
    pub filter: Option<BExpr>,
    pub assignments: Vec<(usize, BExpr)>,
    pub returning: Vec<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeletePlan {
    pub table: TableDef,
    pub access: Access,
    pub filter: Option<BExpr>,
    pub returning: Vec<BExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanKind {
    Select(SelectPlan),
    Insert(InsertPlan),
    Update(UpdatePlan),
    Delete(DeletePlan),
    CreateTable {
        def: TableDef,
        if_not_exists: bool,
    },
    CreateIndex {
        table: String,
        name: String,
        columns: Vec<usize>,
        unique: bool,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    Explain(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub kind: PlanKind,
    /// Columns returned to the client (empty: no RowDescription).
    pub columns: Vec<ColumnInfo>,
    /// Inferred parameter types, `$1` first. `None` = no context; treated as text.
    pub params: Vec<Option<DataType>>,
}

impl Plan {
    pub fn is_write(&self) -> bool {
        !matches!(self.kind, PlanKind::Select(_) | PlanKind::Explain(_))
    }
}

// ------------------------------------------------------------------ binder

#[derive(Debug, Clone)]
struct ScopeCol {
    table: String,
    name: String,
    ty: DataType,
}

/// Binds AST expressions against a row layout.
struct Binder {
    cols: Vec<ScopeCol>,
    params: Vec<Option<DataType>>,
    /// Set while binding the post-aggregation part of a grouped query.
    agg: Option<AggScope>,
}

struct AggScope {
    group_ast: Vec<Expr>,
    group_bound: Vec<BExpr>,
    aggs: Vec<Agg>,
}

fn agg_func(name: &str, star: bool) -> Option<AggFunc> {
    Some(match (name, star) {
        ("count", true) => AggFunc::CountStar,
        ("count", false) => AggFunc::Count,
        ("sum", false) => AggFunc::Sum,
        ("min", false) => AggFunc::Min,
        ("max", false) => AggFunc::Max,
        _ => return None,
    })
}

fn contains_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Func { name, star, args } => {
            agg_func(name, *star).is_some() || args.iter().any(contains_aggregate)
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            contains_aggregate(expr)
        }
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        Expr::Like { expr, pattern, .. } => contains_aggregate(expr) || contains_aggregate(pattern),
        Expr::Literal(_) | Expr::Column { .. } | Expr::Param(_) => false,
    }
}

impl Binder {
    fn new(cols: Vec<ScopeCol>) -> Binder {
        Binder {
            cols,
            params: Vec::new(),
            agg: None,
        }
    }

    fn resolve(&self, table: Option<&str>, name: &str) -> Result<usize> {
        if let Some(t) = table {
            if !self.cols.iter().any(|c| c.table == t) {
                return Err(Error::sql(
                    "42P01",
                    format!("missing FROM-clause entry for table \"{t}\""),
                ));
            }
        }
        let mut found = None;
        for (i, c) in self.cols.iter().enumerate() {
            if c.name == name && table.is_none_or(|t| c.table == t) {
                if found.is_some() {
                    return Err(Error::sql(
                        "42702",
                        format!("column reference \"{name}\" is ambiguous"),
                    ));
                }
                found = Some(i);
            }
        }
        found.ok_or_else(|| Error::sql("42703", format!("column \"{name}\" does not exist")))
    }

    fn note_param(&mut self, e: &BExpr, ty: Option<DataType>) {
        if let (BExpr::Param(i), Some(ty)) = (e, ty) {
            if self.params[*i].is_none() {
                self.params[*i] = Some(ty);
            }
        }
    }

    /// Static type of a bound expression in the *input* row layout.
    fn type_of(&self, e: &BExpr) -> Option<DataType> {
        expr_type(e, &|i| Some(self.cols[i].ty), &self.params)
    }

    /// Make an untyped literal / parameter match the type of the other side.
    fn unify(
        &mut self,
        l: BExpr,
        r: BExpr,
        l_ty: Option<DataType>,
        r_ty: Option<DataType>,
    ) -> Result<(BExpr, BExpr)> {
        self.note_param(&l, r_ty);
        self.note_param(&r, l_ty);
        let fix = |e: BExpr, other: Option<DataType>| -> Result<BExpr> {
            match (e, other) {
                (BExpr::Const(v @ Value::Text(_)), Some(ty)) if ty != DataType::Text => {
                    Ok(BExpr::Const(v.coerce(ty)?))
                }
                (e, _) => Ok(e),
            }
        };
        Ok((fix(l, r_ty)?, fix(r, l_ty)?))
    }

    fn bind(&mut self, e: &Expr) -> Result<BExpr> {
        // In the post-aggregation phase, a whole expression that matches a
        // GROUP BY expression becomes a reference to that group column.
        if let Some(scope) = &self.agg {
            if let Some(i) = scope.group_ast.iter().position(|g| g == e) {
                return Ok(BExpr::Col(i));
            }
        }
        Ok(match e {
            Expr::Literal(v) => BExpr::Const(v.clone()),
            Expr::Param(n) => {
                if self.params.len() < *n {
                    self.params.resize(*n, None);
                }
                BExpr::Param(n - 1)
            }
            Expr::Column { table, name } => {
                let i = self.resolve(table.as_deref(), name)?;
                match &self.agg {
                    None => BExpr::Col(i),
                    Some(scope) => match scope.group_bound.iter().position(|g| *g == BExpr::Col(i)) {
                        Some(g) => BExpr::Col(g),
                        None => {
                            return Err(Error::sql(
                                "42803",
                                format!(
                                    "column \"{name}\" must appear in the GROUP BY clause or be used in an aggregate function"
                                ),
                            ))
                        }
                    },
                }
            }
            Expr::Unary { op, expr } => {
                let inner = self.bind(expr)?;
                match op {
                    UnOp::Neg => {
                        self.note_param(&inner, Some(DataType::Int));
                        BExpr::Neg(Box::new(inner))
                    }
                    UnOp::Not => {
                        self.note_param(&inner, Some(DataType::Bool));
                        BExpr::Not(Box::new(inner))
                    }
                }
            }
            Expr::Binary { op, left, right } => {
                let l = self.bind(left)?;
                let r = self.bind(right)?;
                match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                        self.note_param(&l, Some(DataType::Int));
                        self.note_param(&r, Some(DataType::Int));
                        BExpr::Bin(*op, Box::new(l), Box::new(r))
                    }
                    BinOp::Concat => {
                        self.note_param(&l, Some(DataType::Text));
                        self.note_param(&r, Some(DataType::Text));
                        BExpr::Bin(*op, Box::new(l), Box::new(r))
                    }
                    BinOp::And | BinOp::Or => {
                        self.note_param(&l, Some(DataType::Bool));
                        self.note_param(&r, Some(DataType::Bool));
                        BExpr::Bin(*op, Box::new(l), Box::new(r))
                    }
                    _ => {
                        let (lt, rt) = (self.bound_type(&l), self.bound_type(&r));
                        let (l, r) = self.unify(l, r, lt, rt)?;
                        BExpr::Bin(*op, Box::new(l), Box::new(r))
                    }
                }
            }
            Expr::IsNull { expr, negated } => BExpr::IsNull(Box::new(self.bind(expr)?), *negated),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let mut x = self.bind(expr)?;
                let xt = self.bound_type(&x);
                let mut items = Vec::new();
                for item in list {
                    let b = self.bind(item)?;
                    let bt = self.bound_type(&b);
                    let (nx, nb) = self.unify(x, b, xt, bt)?;
                    x = nx;
                    items.push(nb);
                }
                BExpr::InList(Box::new(x), items, *negated)
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let ge = Expr::Binary {
                    op: BinOp::GtEq,
                    left: expr.clone(),
                    right: low.clone(),
                };
                let le = Expr::Binary {
                    op: BinOp::LtEq,
                    left: expr.clone(),
                    right: high.clone(),
                };
                let both = BExpr::Bin(
                    BinOp::And,
                    Box::new(self.bind(&ge)?),
                    Box::new(self.bind(&le)?),
                );
                if *negated {
                    BExpr::Not(Box::new(both))
                } else {
                    both
                }
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => {
                let x = self.bind(expr)?;
                let p = self.bind(pattern)?;
                self.note_param(&x, Some(DataType::Text));
                self.note_param(&p, Some(DataType::Text));
                BExpr::Like(Box::new(x), Box::new(p), *negated)
            }
            Expr::Cast { expr, ty } => BExpr::Cast(Box::new(self.bind(expr)?), *ty),
            Expr::Func { name, args, star } => {
                if let Some(func) = agg_func(name, *star) {
                    return self.bind_aggregate(func, args);
                }
                let f = match name.as_str() {
                    "coalesce" => Scalar::Coalesce,
                    "lower" => Scalar::Lower,
                    "upper" => Scalar::Upper,
                    "length" | "char_length" => Scalar::Length,
                    "abs" => Scalar::Abs,
                    _ => {
                        return Err(Error::sql(
                            "42883",
                            format!("function {name}() does not exist"),
                        ))
                    }
                };
                let want = match f {
                    Scalar::Coalesce => 1..=usize::MAX,
                    _ => 1..=1,
                };
                if !want.contains(&args.len()) {
                    return Err(Error::sql(
                        "42883",
                        format!("function {name}() called with {} arguments", args.len()),
                    ));
                }
                let mut bound = Vec::new();
                for a in args {
                    bound.push(self.bind(a)?);
                }
                let arg_ty = match f {
                    Scalar::Lower | Scalar::Upper | Scalar::Length => Some(DataType::Text),
                    Scalar::Abs => Some(DataType::Int),
                    Scalar::Coalesce => bound.iter().find_map(|b| self.bound_type(b)),
                };
                for b in &bound {
                    self.note_param(b, arg_ty);
                }
                BExpr::Func(f, bound)
            }
        })
    }

    fn bind_aggregate(&mut self, func: AggFunc, args: &[Expr]) -> Result<BExpr> {
        let Some(scope) = self.agg.take() else {
            return Err(Error::sql(
                "42803",
                "aggregate functions are not allowed here",
            ));
        };
        if func != AggFunc::CountStar && args.len() != 1 {
            self.agg = Some(scope);
            return Err(Error::sql("42883", "aggregate takes exactly one argument"));
        }
        // Bind the argument in the input row layout (agg scope removed, so a
        // nested aggregate is rejected above).
        let arg = match args.first() {
            Some(a) => match self.bind(a) {
                Ok(b) => Some(b),
                Err(e) => {
                    self.agg = Some(scope);
                    return Err(e);
                }
            },
            None => None,
        };
        if func == AggFunc::Sum {
            if let Some(a) = &arg {
                self.note_param(a, Some(DataType::Int));
            }
        }
        let mut scope = scope;
        let agg = Agg { func, arg };
        let slot = match scope.aggs.iter().position(|a| *a == agg) {
            Some(i) => i,
            None => {
                scope.aggs.push(agg);
                scope.aggs.len() - 1
            }
        };
        let col = scope.group_bound.len() + slot;
        self.agg = Some(scope);
        Ok(BExpr::Col(col))
    }

    /// Type of a bound expression in whichever layout is active.
    fn bound_type(&self, e: &BExpr) -> Option<DataType> {
        match &self.agg {
            None => self.type_of(e),
            Some(scope) => {
                let g = scope.group_bound.len();
                let col_ty = |i: usize| {
                    if i < g {
                        self.type_of(&scope.group_bound[i])
                    } else {
                        agg_type(&scope.aggs[i - g], &|c| Some(self.cols[c].ty), &self.params)
                    }
                };
                expr_type(e, &col_ty, &self.params)
            }
        }
    }
}

fn agg_type(
    a: &Agg,
    col: &dyn Fn(usize) -> Option<DataType>,
    params: &[Option<DataType>],
) -> Option<DataType> {
    match a.func {
        AggFunc::CountStar | AggFunc::Count | AggFunc::Sum => Some(DataType::Int),
        AggFunc::Min | AggFunc::Max => a.arg.as_ref().and_then(|e| expr_type(e, col, params)),
    }
}

pub fn expr_type(
    e: &BExpr,
    col: &dyn Fn(usize) -> Option<DataType>,
    params: &[Option<DataType>],
) -> Option<DataType> {
    match e {
        BExpr::Const(v) => v.data_type(),
        BExpr::Col(i) => col(*i),
        BExpr::Param(i) => Some(params.get(*i).copied().flatten().unwrap_or(DataType::Text)),
        BExpr::Neg(_) => Some(DataType::Int),
        BExpr::Not(_) | BExpr::IsNull(..) | BExpr::InList(..) | BExpr::Like(..) => {
            Some(DataType::Bool)
        }
        BExpr::Bin(op, ..) => Some(match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => DataType::Int,
            BinOp::Concat => DataType::Text,
            _ => DataType::Bool,
        }),
        BExpr::Func(f, args) => match f {
            Scalar::Lower | Scalar::Upper => Some(DataType::Text),
            Scalar::Length | Scalar::Abs => Some(DataType::Int),
            Scalar::Coalesce => args.iter().find_map(|a| expr_type(a, col, params)),
        },
        BExpr::Cast(_, ty) => Some(*ty),
    }
}

fn output_name(e: &Expr) -> String {
    match e {
        Expr::Column { name, .. } => name.clone(),
        Expr::Func { name, .. } => name.clone(),
        Expr::Cast { expr, .. } => output_name(expr),
        _ => "?column?".into(),
    }
}

fn split_conjuncts(e: BExpr, out: &mut Vec<BExpr>) {
    match e {
        BExpr::Bin(BinOp::And, l, r) => {
            split_conjuncts(*l, out);
            split_conjuncts(*r, out);
        }
        other => out.push(other),
    }
}

/// Largest column position referenced by `e`, if any.
fn max_col(e: &BExpr) -> Option<usize> {
    let mut m: Option<usize> = None;
    visit_cols(e, &mut |i| m = Some(m.map_or(i, |x| x.max(i))));
    m
}

fn visit_cols(e: &BExpr, f: &mut dyn FnMut(usize)) {
    match e {
        BExpr::Col(i) => f(*i),
        BExpr::Const(_) | BExpr::Param(_) => {}
        BExpr::Neg(x) | BExpr::Not(x) | BExpr::IsNull(x, _) | BExpr::Cast(x, _) => visit_cols(x, f),
        BExpr::Bin(_, l, r) | BExpr::Like(l, r, _) => {
            visit_cols(l, f);
            visit_cols(r, f);
        }
        BExpr::InList(x, list, _) => {
            visit_cols(x, f);
            list.iter().for_each(|i| visit_cols(i, f));
        }
        BExpr::Func(_, args) => args.iter().for_each(|a| visit_cols(a, f)),
    }
}

// ------------------------------------------------------------- access paths

/// Every access path `table` (columns from `offset`) could use: each key
/// (primary key, secondary indexes) that some conjunct can drive, then a
/// full scan. A conjunct can drive a key range if its other side only uses
/// columns before `offset` (outer tables of a join), constants or
/// parameters. `for_order`: also offer whole-index scans, which read no
/// fewer rows but return them in index order (ORDER BY ... LIMIT).
///
/// The planner keeps the cheapest by cost (`cost.rs`); ties go to the
/// earlier candidate, so to an index over the full scan.
fn access_candidates(
    table: &TableDef,
    offset: usize,
    conjuncts: &[BExpr],
    for_order: bool,
) -> Vec<Access> {
    let known = |e: &BExpr| max_col(e).is_none_or(|m| m < offset);
    // Find `Col(offset + c) <op> e` with `e` known; returns (op, e).
    let find = |c: usize, ops: &[BinOp]| -> Vec<(BinOp, BExpr)> {
        let mut v = Vec::new();
        for cj in conjuncts {
            if let BExpr::Bin(op, l, r) = cj {
                if **l == BExpr::Col(offset + c) && ops.contains(op) && known(r) {
                    v.push((*op, (**r).clone()));
                } else if **r == BExpr::Col(offset + c) && ops.contains(&op.flip()) && known(l) {
                    v.push((op.flip(), (**l).clone()));
                }
            }
        }
        v
    };

    let mut candidates: Vec<(Option<usize>, &[usize])> = Vec::new();
    if !table.pk.is_empty() {
        candidates.push((None, &table.pk));
    }
    for (i, ix) in table.indexes.iter().enumerate() {
        candidates.push((Some(i), &ix.columns));
    }

    let mut out = Vec::new();
    for (index, cols) in candidates {
        let mut eq = Vec::new();
        for &c in cols {
            match find(c, &[BinOp::Eq]).into_iter().next() {
                Some((_, e)) => eq.push(e),
                None => break,
            }
        }
        let (mut lower, mut upper) = (None, None);
        if let Some(&c) = cols.get(eq.len()) {
            for (op, e) in find(c, &[BinOp::Lt, BinOp::LtEq, BinOp::Gt, BinOp::GtEq]) {
                match op {
                    BinOp::Gt | BinOp::GtEq if lower.is_none() => {
                        lower = Some((op == BinOp::GtEq, e))
                    }
                    BinOp::Lt | BinOp::LtEq if upper.is_none() => {
                        upper = Some((op == BinOp::LtEq, e))
                    }
                    _ => {}
                }
            }
        }
        let bounded = !eq.is_empty() || lower.is_some() || upper.is_some();
        // An unbounded primary-key scan is the full scan itself.
        if bounded || (for_order && index.is_some()) {
            out.push(Access::Key {
                index,
                eq,
                lower,
                upper,
            });
        }
    }
    out.push(Access::FullScan);
    out
}

/// Statistics of `tables` not loaded yet. Read from the catalog in the
/// statement's own snapshot, so a plan never mixes two ANALYZE runs.
fn load_stats<'a>(
    tx: &impl PageRead,
    env: &PlanEnv,
    tables: impl IntoIterator<Item = &'a TableDef>,
    stats: &mut cost::Stats,
) -> Result<()> {
    for t in tables {
        if !stats.contains_key(&t.name) {
            if let Some(s) = env.stats.get(tx, t)? {
                stats.insert(t.name.clone(), s);
            }
        }
    }
    Ok(())
}

/// Keep only the candidate that wins whatever the statistics say, if there
/// is one: one row by its unique key, or a primary-key range when no
/// secondary index competes. A primary-key range reads a subset of the
/// full scan's rows, in the same order, so it never costs more (unless
/// the session disabled index scans and not full scans). Planning such
/// queries (`WHERE id = $1`, `WHERE id BETWEEN ..`) reads no statistics.
fn prune_dominated(table: &TableDef, settings: &cost::Settings, cands: &mut Vec<Access>) {
    if let Some(i) = cands.iter().position(|a| cost::unique_lookup(table, a)) {
        *cands = vec![cands.swap_remove(i)];
        return;
    }
    let pk_only = cands
        .iter()
        .all(|a| matches!(a, Access::FullScan | Access::Key { index: None, .. }));
    if pk_only && cands.len() > 1 && (settings.enable_indexscan || !settings.enable_seqscan) {
        cands.truncate(1);
    }
}

/// The path for a single-table UPDATE or DELETE: the cheapest scan.
fn choose_dml_access(
    tx: &impl PageRead,
    env: &PlanEnv,
    table: &TableDef,
    conjuncts: &[BExpr],
) -> Result<Access> {
    let mut cands = access_candidates(table, 0, conjuncts, false);
    prune_dominated(table, &env.settings, &mut cands);
    if cands.len() == 1 {
        return Ok(cands.remove(0));
    }
    let mut stats = cost::Stats::new();
    load_stats(tx, env, [table], &mut stats)?;
    let e = cost::estimator(&stats, [table]);
    let mut best: Option<(f64, Access)> = None;
    for a in cands {
        let c = cost::scan_cost(&e, &stats, &env.settings, table, 0, &a, conjuncts).total;
        if best.as_ref().is_none_or(|(b, _)| c < *b) {
            best = Some((c, a));
        }
    }
    Ok(best.map_or(Access::FullScan, |(_, a)| a))
}

/// Does the access path already return rows in ORDER BY order? Only a
/// single table, not grouped, ascending keys.
///
/// A key scan returns rows ordered by its key columns: the primary key, or
/// the index columns followed by the primary key (an index entry is
/// `index key ++ primary key`). Columns fixed by `=` are constant across
/// the rows and may appear anywhere in ORDER BY.
///
/// NULLs: the key encoding sorts NULL *first*, ORDER BY puts it *last*
/// (PostgreSQL's ASC NULLS LAST). So each ordering column must be unable to
/// be NULL in the result: NOT NULL, part of the primary key, or the column
/// the range bounds (`k > 5` rejects NULL rows).
fn order_satisfied(p: &SelectPlan, grouped: bool) -> bool {
    if p.order.is_empty() {
        return true;
    }
    if p.sources.len() != 1 || grouped {
        return false;
    }
    let src = &p.sources[0];
    let t = &src.table;
    let (key_cols, eq_len, ranged): (Vec<usize>, usize, bool) = match &src.access {
        Access::FullScan => (t.pk.clone(), 0, false),
        Access::Key {
            index,
            eq,
            lower,
            upper,
        } => {
            let mut cols = match index {
                None => Vec::new(),
                Some(i) => t.indexes[*i].columns.clone(),
            };
            cols.extend(&t.pk);
            (cols, eq.len(), lower.is_some() || upper.is_some())
        }
    };
    // A table without a primary key is in hidden row id order: `key_cols`
    // is empty for a full scan, so no ORDER BY column matches below.
    let mut next = eq_len;
    for (k, desc) in &p.order {
        if *desc {
            return false; // no backward scans
        }
        let c = match k {
            SortKey::Expr(BExpr::Col(c)) => *c,
            SortKey::Output(o) => match p.outputs[*o] {
                BExpr::Col(c) => c,
                _ => return false,
            },
            _ => return false,
        };
        if key_cols[..eq_len.min(key_cols.len())].contains(&c) {
            continue;
        }
        if key_cols.get(next) != Some(&c) {
            return false;
        }
        let null_free = t.columns[c].not_null || t.pk.contains(&c) || (next == eq_len && ranged);
        if !null_free {
            return false;
        }
        next += 1;
    }
    true
}

// ------------------------------------------------------------------ planner

/// Plan with the default settings (everything enabled) and no cache.
pub fn plan(tx: &impl PageRead, stmt: &Statement) -> Result<Plan> {
    plan_with(tx, stmt, &PlanEnv::default())
}

pub fn plan_with(tx: &impl PageRead, stmt: &Statement, env: &PlanEnv) -> Result<Plan> {
    match stmt {
        Statement::Select(s) => plan_select(tx, s, env),
        Statement::Insert {
            table,
            columns,
            rows,
            on_conflict_do_nothing,
            returning,
        } => plan_insert(
            tx,
            table,
            columns.as_deref(),
            rows,
            *on_conflict_do_nothing,
            returning,
        ),
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let def = catalog::require_table(tx, table)?;
            let mut b = Binder::new(table_scope(&def, &def.name));
            let mut assigns = Vec::new();
            let mut seen = HashSet::new();
            for (col, e) in assignments {
                let i = def.column_index(col).ok_or_else(|| {
                    Error::sql(
                        "42703",
                        format!("column \"{col}\" of relation \"{table}\" does not exist"),
                    )
                })?;
                if !seen.insert(i) {
                    return Err(Error::sql(
                        "42601",
                        format!("multiple assignments to column \"{col}\""),
                    ));
                }
                let be = b.bind(e)?;
                b.note_param(&be, Some(def.columns[i].ty));
                assigns.push((i, be));
            }
            let (filter, access) = bind_filter(tx, env, &mut b, &def, filter.as_ref())?;
            let (returning, columns) = bind_returning(&mut b, returning)?;
            Ok(Plan {
                kind: PlanKind::Update(UpdatePlan {
                    table: def,
                    access,
                    filter,
                    assignments: assigns,
                    returning,
                }),
                columns,
                params: b.params,
            })
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let def = catalog::require_table(tx, table)?;
            let mut b = Binder::new(table_scope(&def, &def.name));
            let (filter, access) = bind_filter(tx, env, &mut b, &def, filter.as_ref())?;
            let (returning, columns) = bind_returning(&mut b, returning)?;
            Ok(Plan {
                kind: PlanKind::Delete(DeletePlan {
                    table: def,
                    access,
                    filter,
                    returning,
                }),
                columns,
                params: b.params,
            })
        }
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
        } => {
            let mut cols = Vec::new();
            let mut names = HashSet::new();
            let mut pk = Vec::new();
            for (i, c) in columns.iter().enumerate() {
                if !names.insert(c.name.clone()) {
                    return Err(Error::sql(
                        "42701",
                        format!("column \"{}\" specified more than once", c.name),
                    ));
                }
                if c.primary_key {
                    pk.push(i);
                }
                cols.push(catalog::Column {
                    name: c.name.clone(),
                    ty: c.ty,
                    not_null: c.not_null,
                });
            }
            if !primary_key.is_empty() {
                if !pk.is_empty() {
                    return Err(Error::sql("42P16", "multiple primary keys are not allowed"));
                }
                for n in primary_key {
                    let i = cols.iter().position(|c| &c.name == n).ok_or_else(|| {
                        Error::sql(
                            "42703",
                            format!("column \"{n}\" named in key does not exist"),
                        )
                    })?;
                    cols[i].not_null = true;
                    pk.push(i);
                }
            } else if pk.len() > 1 {
                return Err(Error::sql("42P16", "multiple primary keys are not allowed"));
            }
            if cols.is_empty() {
                return Err(Error::sql("42601", "a table needs at least one column"));
            }
            Ok(Plan {
                kind: PlanKind::CreateTable {
                    def: TableDef {
                        name: name.clone(),
                        columns: cols,
                        pk,
                        root: 0, // allocated at execution
                        indexes: Vec::new(),
                        next_rowid: 1,
                        owner: String::new(), // set by the session
                    },
                    if_not_exists: *if_not_exists,
                },
                columns: Vec::new(),
                params: Vec::new(),
            })
        }
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        } => {
            let def = catalog::require_table(tx, table)?;
            let mut idx = Vec::new();
            for c in columns {
                idx.push(def.column_index(c).ok_or_else(|| {
                    Error::sql("42703", format!("column \"{c}\" does not exist"))
                })?);
            }
            Ok(Plan {
                kind: PlanKind::CreateIndex {
                    table: table.clone(),
                    name: name.clone(),
                    columns: idx,
                    unique: *unique,
                    if_not_exists: *if_not_exists,
                },
                columns: Vec::new(),
                params: Vec::new(),
            })
        }
        Statement::DropTable { name, if_exists } => Ok(Plan {
            kind: PlanKind::DropTable {
                name: name.clone(),
                if_exists: *if_exists,
            },
            columns: Vec::new(),
            params: Vec::new(),
        }),
        Statement::Explain(inner) => {
            let p = plan_with(tx, inner, env)?;
            // Statistics of every table the plan reads, for the estimates.
            let tables: Vec<&TableDef> = match &p.kind {
                PlanKind::Select(s) => s.sources.iter().map(|s| &s.table).collect(),
                PlanKind::Update(u) => vec![&u.table],
                PlanKind::Delete(d) => vec![&d.table],
                _ => Vec::new(),
            };
            let mut stats = cost::Stats::new();
            load_stats(tx, env, tables, &mut stats)?;
            Ok(Plan {
                kind: PlanKind::Explain(super::explain::render(&p, &stats, &env.settings)),
                columns: vec![ColumnInfo {
                    name: "QUERY PLAN".into(),
                    ty: Some(DataType::Text),
                }],
                params: p.params,
            })
        }
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Set { .. }
        | Statement::Show { .. }
        | Statement::Empty => Err(Error::sql("XX000", "session statement reached the planner")),
        Statement::Grant { .. } => Err(Error::sql("0A000", "EXPLAIN is not supported for GRANT")),
        Statement::Analyze { .. } => {
            Err(Error::sql("0A000", "EXPLAIN is not supported for ANALYZE"))
        }
    }
}

fn table_scope(def: &TableDef, alias: &str) -> Vec<ScopeCol> {
    def.columns
        .iter()
        .map(|c| ScopeCol {
            table: alias.to_string(),
            name: c.name.clone(),
            ty: c.ty,
        })
        .collect()
}

fn bind_filter(
    tx: &impl PageRead,
    env: &PlanEnv,
    b: &mut Binder,
    def: &TableDef,
    filter: Option<&Expr>,
) -> Result<(Option<BExpr>, Access)> {
    let Some(f) = filter else {
        return Ok((None, Access::FullScan));
    };
    let bound = b.bind(f)?;
    b.note_param(&bound, Some(DataType::Bool));
    let mut conj = Vec::new();
    split_conjuncts(bound.clone(), &mut conj);
    let access = choose_dml_access(tx, env, def, &conj)?;
    Ok((Some(bound), access))
}

fn bind_returning(b: &mut Binder, items: &[SelectItem]) -> Result<(Vec<BExpr>, Vec<ColumnInfo>)> {
    let mut exprs = Vec::new();
    let mut cols = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                for (i, c) in b.cols.iter().enumerate() {
                    exprs.push(BExpr::Col(i));
                    cols.push(ColumnInfo {
                        name: c.name.clone(),
                        ty: Some(c.ty),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let e = b.bind(expr)?;
                cols.push(ColumnInfo {
                    name: alias.clone().unwrap_or_else(|| output_name(expr)),
                    ty: b.type_of(&e),
                });
                exprs.push(e);
            }
        }
    }
    Ok((exprs, cols))
}

fn plan_insert(
    tx: &impl PageRead,
    table: &str,
    columns: Option<&[String]>,
    rows: &[Vec<Expr>],
    on_conflict_do_nothing: bool,
    returning: &[SelectItem],
) -> Result<Plan> {
    let def = catalog::require_table(tx, table)?;
    let targets: Vec<usize> = match columns {
        None => (0..def.columns.len()).collect(),
        Some(names) => {
            let mut v = Vec::new();
            for n in names {
                let i = def.column_index(n).ok_or_else(|| {
                    Error::sql(
                        "42703",
                        format!("column \"{n}\" of relation \"{table}\" does not exist"),
                    )
                })?;
                if v.contains(&i) {
                    return Err(Error::sql(
                        "42701",
                        format!("column \"{n}\" specified more than once"),
                    ));
                }
                v.push(i);
            }
            v
        }
    };
    // VALUES expressions cannot reference columns: bind with an empty scope.
    let mut b = Binder::new(Vec::new());
    let mut bound_rows = Vec::new();
    for row in rows {
        if row.len() != targets.len() {
            return Err(Error::sql(
                "42601",
                format!(
                    "INSERT has {} expressions but {} target columns",
                    row.len(),
                    targets.len()
                ),
            ));
        }
        let mut full: Vec<Option<BExpr>> = vec![None; def.columns.len()];
        for (e, &col) in row.iter().zip(&targets) {
            let be = b.bind(e)?;
            b.note_param(&be, Some(def.columns[col].ty));
            full[col] = Some(be);
        }
        bound_rows.push(full);
    }
    let mut rb = Binder::new(table_scope(&def, &def.name));
    rb.params = b.params;
    let (returning, cols) = bind_returning(&mut rb, returning)?;
    Ok(Plan {
        kind: PlanKind::Insert(InsertPlan {
            table: def,
            rows: bound_rows,
            on_conflict_do_nothing,
            returning,
        }),
        columns: cols,
        params: rb.params,
    })
}

fn plan_select(tx: &impl PageRead, s: &Select, env: &PlanEnv) -> Result<Plan> {
    // 1. FROM: load tables, build the combined row layout.
    let mut sources = Vec::new();
    let mut scope = Vec::new();
    let mut aliases = HashSet::new();
    if let Some(from) = &s.from {
        let refs = std::iter::once((JoinKind::Inner, &from.first, None))
            .chain(from.joins.iter().map(|j| (j.kind, &j.table, j.on.as_ref())));
        for (kind, tref, on) in refs {
            let def = catalog::require_table(tx, &tref.name)?;
            let alias = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
            if !aliases.insert(alias.clone()) {
                return Err(Error::sql(
                    "42712",
                    format!("table name \"{alias}\" specified more than once"),
                ));
            }
            let offset = scope.len();
            scope.extend(table_scope(&def, &alias));
            sources.push((def, alias, offset, kind, on));
        }
    }
    let width = scope.len();
    let mut b = Binder::new(scope);

    // 2. ON clauses (bound against all columns up to and including their table).
    let mut planned: Vec<Source> = Vec::new();
    for (def, alias, offset, kind, on) in sources {
        let mut on_conj = Vec::new();
        if let Some(on) = on {
            let e = b.bind(on)?;
            if let Some(m) = max_col(&e) {
                if m >= offset + def.columns.len() {
                    return Err(Error::sql(
                        "42P01",
                        "JOIN ... ON refers to a table that is joined later",
                    ));
                }
            }
            split_conjuncts(e, &mut on_conj);
        }
        planned.push(Source {
            table: def,
            alias,
            offset,
            kind,
            access: Access::FullScan,
            on: on_conj,
            filters: Vec::new(),
        });
    }

    // 3. WHERE: split into conjuncts, push each to the earliest level that
    //    has all its columns.
    let mut residual = Vec::new();
    if let Some(f) = &s.filter {
        if contains_aggregate(f) {
            return Err(Error::sql(
                "42803",
                "aggregate functions are not allowed in WHERE",
            ));
        }
        let e = b.bind(f)?;
        b.note_param(&e, Some(DataType::Bool));
        let mut conj = Vec::new();
        split_conjuncts(e, &mut conj);
        for c in conj {
            let level = match max_col(&c) {
                None => 0,
                Some(m) => planned.iter().rposition(|src| src.offset <= m).unwrap_or(0),
            };
            match planned.get_mut(level) {
                Some(src) => src.filters.push(c),
                None => residual.push(c), // no FROM: e.g. SELECT 1 WHERE $1
            }
        }
    }

    // 4. Conditions each table's access path may use. Inner joins may use
    //    WHERE conjuncts too; a LEFT JOIN's inner side may only use its ON
    //    clause (a WHERE conjunct there filters after null-extension). The
    //    path itself is chosen last (step 9), once ORDER BY and LIMIT are
    //    known: they change which path is cheapest.
    let usable: Vec<Vec<BExpr>> = planned
        .iter()
        .map(|src| {
            let mut u = src.on.clone();
            if src.kind == JoinKind::Inner {
                u.extend(src.filters.iter().cloned());
            }
            u
        })
        .collect();

    // 5. Aggregation.
    let grouped = !s.group_by.is_empty()
        || s.having.is_some()
        || s.items
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))
        || s.order_by.iter().any(|o| contains_aggregate(&o.expr));
    let input_types: Vec<DataType> = b.cols.iter().map(|c| c.ty).collect();
    if grouped {
        let mut group_bound = Vec::new();
        for g in &s.group_by {
            if contains_aggregate(g) {
                return Err(Error::sql(
                    "42803",
                    "aggregate functions are not allowed in GROUP BY",
                ));
            }
            group_bound.push(b.bind(g)?);
        }
        b.agg = Some(AggScope {
            group_ast: s.group_by.clone(),
            group_bound,
            aggs: Vec::new(),
        });
    }

    // 6. Output list.
    let mut outputs = Vec::new();
    let mut columns = Vec::new();
    for item in &s.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                if grouped {
                    return Err(Error::sql("42803", "SELECT * is not allowed with GROUP BY"));
                }
                let only = match item {
                    SelectItem::QualifiedWildcard(t) => {
                        if !b.cols.iter().any(|c| &c.table == t) {
                            return Err(Error::sql(
                                "42P01",
                                format!("missing FROM-clause entry for table \"{t}\""),
                            ));
                        }
                        Some(t.clone())
                    }
                    _ => None,
                };
                if b.cols.is_empty() {
                    return Err(Error::sql(
                        "42601",
                        "SELECT * with no tables specified is not valid",
                    ));
                }
                for (i, c) in b.cols.iter().enumerate() {
                    if only.as_ref().is_none_or(|t| &c.table == t) {
                        outputs.push(BExpr::Col(i));
                        columns.push(ColumnInfo {
                            name: c.name.clone(),
                            ty: Some(c.ty),
                        });
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let e = b.bind(expr)?;
                columns.push(ColumnInfo {
                    name: alias.clone().unwrap_or_else(|| output_name(expr)),
                    ty: b.bound_type(&e),
                });
                outputs.push(e);
            }
        }
    }

    let having = match &s.having {
        Some(h) => {
            let e = b.bind(h)?;
            b.note_param(&e, Some(DataType::Bool));
            Some(e)
        }
        None => None,
    };

    // 7. ORDER BY: output position (`ORDER BY 2`), output alias, or expression.
    let mut order = Vec::new();
    for o in &s.order_by {
        let key = match &o.expr {
            Expr::Literal(Value::Int(n)) => {
                if *n < 1 || *n as usize > outputs.len() {
                    return Err(Error::sql(
                        "42P10",
                        format!("ORDER BY position {n} is not in select list"),
                    ));
                }
                SortKey::Output(*n as usize - 1)
            }
            Expr::Column { table: None, name }
                if columns.iter().any(|c| &c.name == name)
                    && s.items.iter().any(
                        |i| matches!(i, SelectItem::Expr { alias: Some(a), .. } if a == name),
                    ) =>
            {
                SortKey::Output(columns.iter().position(|c| &c.name == name).unwrap())
            }
            e => SortKey::Expr(b.bind(e)?),
        };
        order.push((key, o.desc));
    }

    let mut bind_count = |e: &Option<Expr>, what: &str| -> Result<Option<BExpr>> {
        match e {
            None => Ok(None),
            Some(e) => {
                let saved = b.agg.take();
                let r = b.bind(e);
                b.agg = saved;
                let r = r?;
                if max_col(&r).is_some() {
                    return Err(Error::sql(
                        "42P10",
                        format!("argument of {what} must not contain variables"),
                    ));
                }
                b.note_param(&r, Some(DataType::Int));
                Ok(Some(r))
            }
        }
    };
    let limit = bind_count(&s.limit, "LIMIT")?;
    let offset = bind_count(&s.offset, "OFFSET")?;

    let agg = b.agg.take().map(|scope| AggPlan {
        group_by: scope.group_bound,
        aggs: scope.aggs,
    });
    // Conjuncts that reference no table at all when there is no FROM
    // (`SELECT 1 WHERE $1`): checked once on the single empty input row.
    let const_filter = if residual.is_empty() {
        None
    } else {
        Some(and_all(residual))
    };
    let _ = input_types;
    let mut plan = SelectPlan {
        sources: planned,
        width,
        const_filter,
        agg,
        having,
        outputs,
        columns: columns.clone(),
        order,
        sort_needed: false,
        limit,
        offset,
    };

    // 9. Access paths, by cost. For each table, every candidate is costed
    //    as part of the whole query (`cost::select_costs`): a path that
    //    returns rows in ORDER BY order saves the sort, and under a LIMIT
    //    it stops early. In a nested loop the choice for one table does not
    //    change the others' costs, so choosing one table at a time, outer
    //    first, finds the cheapest combination.
    let for_order = plan.sources.len() == 1 && !grouped && !plan.order.is_empty();
    let mut cands: Vec<Vec<Access>> = plan
        .sources
        .iter()
        .zip(&usable)
        .map(|(src, u)| access_candidates(&src.table, src.offset, u, for_order))
        .collect();
    for (src, c) in plan.sources.iter().zip(cands.iter_mut()) {
        prune_dominated(&src.table, &env.settings, c);
    }
    for (src, c) in plan.sources.iter_mut().zip(&cands) {
        src.access = c.last().cloned().unwrap_or(Access::FullScan);
    }
    if cands.iter().any(|c| c.len() > 1) {
        let mut stats = cost::Stats::new();
        load_stats(tx, env, plan.sources.iter().map(|s| &s.table), &mut stats)?;
        for (k, c) in cands.into_iter().enumerate() {
            if c.len() == 1 {
                continue;
            }
            let mut best: Option<(f64, Access)> = None;
            for a in c {
                plan.sources[k].access = a.clone();
                plan.sort_needed = !order_satisfied(&plan, grouped);
                let total = cost::select_costs(&plan, &stats, &env.settings).top.total;
                if best.as_ref().is_none_or(|(b, _)| total < *b) {
                    best = Some((total, a));
                }
            }
            if let Some((_, a)) = best {
                plan.sources[k].access = a;
            }
        }
    }
    plan.sort_needed = !order_satisfied(&plan, grouped);
    Ok(Plan {
        kind: PlanKind::Select(plan),
        columns,
        params: b.params,
    })
}

fn and_all(mut v: Vec<BExpr>) -> BExpr {
    let first = v.remove(0);
    v.into_iter().fold(first, |acc, e| {
        BExpr::Bin(BinOp::And, Box::new(acc), Box::new(e))
    })
}
