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
use std::rc::Rc;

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
    /// Searched `CASE`: the value of the first branch whose condition is
    /// TRUE, else the last expression. A simple `CASE x WHEN v` is bound
    /// as `CASE WHEN x = v`.
    Case(Vec<(BExpr, BExpr)>, Box<BExpr>),
    /// In a correlated subquery: the k-th value it reads from the
    /// enclosing query (`SubExpr::args`), of that column's type. Constant
    /// for one run of the subquery, like a parameter.
    Outer(usize, DataType),
    /// A subquery the planner did not turn into a join, run by the
    /// executor (docs/loopdb/24-subqueries.md).
    Sub(Box<SubExpr>),
}

/// A use of `SelectPlan::subplans[id]` in an expression.
#[derive(Debug, Clone, PartialEq)]
pub struct SubExpr {
    pub id: usize,
    /// The enclosing query's values the subquery reads, in this query's
    /// row: `BExpr::Outer(k)` in the subquery is `args[k]` here.
    pub args: Vec<BExpr>,
    /// `x` of `x IN (SELECT ...)`.
    pub test: Option<BExpr>,
    /// Bool for EXISTS and IN, the output column's for a scalar subquery.
    pub ty: Option<DataType>,
}

/// What a subplan's rows are used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubKind {
    /// `(SELECT ...)`: no row is NULL, two rows are an error.
    Scalar,
    /// `EXISTS (SELECT ...)`.
    Exists,
    /// `x IN (SELECT ...)`: the rows, as a hash set.
    In,
    /// A subquery in FROM (or a `WITH` name): its rows, as a table.
    Rows,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubPlan {
    pub plan: SelectPlan,
    pub kind: SubKind,
    /// Its alias, for EXPLAIN: the FROM name, or empty.
    pub name: String,
}

/// A source that is a subquery in FROM: `SelectPlan::subplans[id]`, run
/// with `args` (values of the enclosing query, if this query is itself a
/// correlated subquery).
#[derive(Debug, Clone, PartialEq)]
pub struct Derived {
    pub id: usize,
    pub args: Vec<BExpr>,
    /// Estimated rows, the statistics of its made-up table.
    pub rows: f64,
    /// Sets of columns no two of its rows share (see `unique_outputs`);
    /// an empty set: at most one row.
    pub unique: Vec<Vec<usize>>,
}

/// Column sets of `p`'s output that no two of its rows share: every
/// GROUP BY key, when each is an output column (groups are distinct); or
/// no columns at all for an aggregate without GROUP BY (one row). Used
/// where a primary key would be (`rewrite::unique_on`).
pub fn unique_outputs(p: &SelectPlan) -> Vec<Vec<usize>> {
    let Some(a) = &p.agg else {
        return Vec::new();
    };
    if a.group_by.is_empty() {
        return vec![Vec::new()];
    }
    // After aggregation, group key g is column g of the row.
    let cols: Option<Vec<usize>> = (0..a.group_by.len())
        .map(|g| p.outputs.iter().position(|o| *o == BExpr::Col(g)))
        .collect();
    cols.into_iter().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    Coalesce,
    Lower,
    Upper,
    Length,
    Abs,
    /// `substr(s, from[, count])`, PostgreSQL's: characters counted from
    /// 1, a start before 1 still counts toward `count`.
    Substr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    CountStar,
    Count,
    Sum,
    Min,
    Max,
    /// `count(DISTINCT x)`.
    CountDistinct,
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
    /// For a subquery in FROM, a table made up of its output columns: no
    /// primary key, no index, no root.
    pub table: TableDef,
    pub alias: String,
    pub derived: Option<Derived>,
    /// Position of this table's first column in the combined row.
    pub offset: usize,
    pub kind: JoinKind,
    /// How this table is joined to the rows before it (always
    /// `NestedLoop` for the first table).
    pub method: JoinMethod,
    /// Nested loop: read per outer row, may use outer columns. Hash and
    /// merge: read once, uses constants only.
    pub access: Access,
    /// Conditions checked once this table's columns are in the row:
    /// the ON clause, plus WHERE conjuncts pushed down to this level.
    pub on: Vec<BExpr>,
    pub filters: Vec<BExpr>,
}

/// Join algorithms. Every one checks all of `on` and `filters` on each
/// candidate row, as the nested loop does; the keys only decide which
/// inner rows are candidates. So a key must never miss a row SQL `=`
/// would match: keys are columns of the same type on both sides, where
/// `Value` equality is SQL equality, and NULL keys match nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinMethod {
    /// For each outer row, read this table through `access`.
    NestedLoop,
    /// Read this table once into a hash table on `inner` (column numbers
    /// of this table); probe it with the `outer` columns of each outer
    /// row (positions in the combined row).
    Hash {
        outer: Vec<usize>,
        inner: Vec<usize>,
        /// Conditions on this table alone, applied while building.
        build_filter: Vec<BExpr>,
    },
    /// Read this table once, sorted on `inner`; the outer rows arrive in
    /// `outer` order (a column of the first table that its access path
    /// returns in order), so one forward pass over both finds every match.
    Merge {
        outer: usize,
        inner: usize,
        build_filter: Vec<BExpr>,
    },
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
    /// Run by the vectorized executor (`vector.rs`): one table, and
    /// `SET enable_vectorized` on.
    pub vectorized: bool,
    /// Columns of the combined row that any expression reads; scans
    /// decode only these (the others stay NULL), and in a join the first
    /// table and the hash/merge build sides are read in batches
    /// (docs/loopdb/23-tpch.md). `None` with `SET enable_vectorized =
    /// off`: every column, row by row.
    pub decode: Option<Vec<bool>>,
    /// Subqueries the expressions and sources refer to by position.
    pub subplans: Vec<SubPlan>,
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
    /// 0 for the query's own tables, k for the k-th subquery's (docs
    /// loopdb/21): a subquery sees its own tables first, then the outer
    /// query's; the outer query never sees a subquery's.
    scope: usize,
}

/// Binds AST expressions against a row layout.
struct Binder<'p> {
    cols: Vec<ScopeCol>,
    /// The scopes names resolve in, innermost last.
    visible: Vec<usize>,
    params: Vec<Option<DataType>>,
    /// Set while binding the post-aggregation part of a grouped query.
    agg: Option<AggScope>,
    /// The enclosing queries' names, nearest first: a name not found here
    /// is looked up there, making this query a correlated subquery.
    outer: Vec<Level>,
    /// The enclosing queries' columns this query reads, as (depth,
    /// position, type); `BExpr::Outer(k)` is `captures[k]`.
    captures: Vec<(usize, usize, DataType)>,
    subplans: Vec<SubPlan>,
    /// Plans subqueries; `None` in INSERT, UPDATE and DELETE.
    planner: Option<&'p dyn SubPlanner>,
}

/// The names one enclosing query level resolves (its row layout and the
/// scopes visible where the subquery appears).
#[derive(Clone)]
struct Level {
    cols: Vec<ScopeCol>,
    visible: Vec<usize>,
}

/// A planned subquery, before it becomes a `SubPlan` of its parent.
struct SubOut {
    plan: SelectPlan,
    params: Vec<Option<DataType>>,
    /// (depth, position, type) relative to the subquery's `outer` levels.
    captures: Vec<(usize, usize, DataType)>,
}

/// Plans a subquery in the scope it appears in.
trait SubPlanner {
    /// `q` with `outer` as its enclosing levels; `params` are the
    /// statement's parameter types so far, returned with the subquery's.
    fn plan_sub(
        &self,
        q: &Select,
        outer: Vec<Level>,
        params: Vec<Option<DataType>>,
    ) -> Result<SubOut>;
    /// The `WITH` query a FROM name refers to, if any.
    fn cte(&self, name: &str) -> Option<Rc<CteDef>>;
    /// Planning statistics: the estimated output rows of a plan.
    fn rows(&self, p: &SelectPlan) -> Result<f64>;
}

/// A `WITH` query and the names visible where it was defined.
struct CteDef {
    name: String,
    columns: Vec<String>,
    query: Select,
    scope: Vec<Rc<CteDef>>,
    /// How many enclosing levels the query with the `WITH` had: the
    /// body resolves names in those, wherever it is referenced from.
    outer_len: usize,
}

/// Limits on planning one statement. Nesting in the text is bounded by
/// the parser (`MAX_EXPR_DEPTH`), but a `WITH` name is planned where it is
/// used: a chain of names nests deeper than the text, and names used twice
/// each multiply the work.
const MAX_QUERY_DEPTH: usize = 128;
const MAX_QUERY_LEVELS: usize = 1000;

/// Per statement: how many query levels have been planned.
struct PlanCount(std::cell::Cell<usize>);

fn too_complex() -> Error {
    Error::sql(
        "54001",
        "statement too complex: too many or too deeply nested subqueries",
    )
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
        Expr::Func {
            name, star, args, ..
        } => agg_func(name, *star).is_some() || args.iter().any(contains_aggregate),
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
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || whens
                    .iter()
                    .any(|(c, t)| contains_aggregate(c) || contains_aggregate(t))
                || otherwise.as_deref().is_some_and(contains_aggregate)
        }
        // A subquery's aggregates are its own.
        Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::Param(_)
        | Expr::InSubquery { .. }
        | Expr::Exists(_)
        | Expr::ScalarSubquery(_) => false,
    }
}

impl<'p> Binder<'p> {
    fn new(cols: Vec<ScopeCol>) -> Binder<'p> {
        Binder {
            cols,
            visible: vec![0],
            params: Vec::new(),
            agg: None,
            outer: Vec::new(),
            captures: Vec::new(),
            subplans: Vec::new(),
            planner: None,
        }
    }

    fn resolve(&self, table: Option<&str>, name: &str) -> Result<usize> {
        resolve_in(&self.cols, &self.visible, table, name)
    }

    /// `BExpr::Outer` for column `col` of the enclosing level `depth`
    /// (1 = the nearest), reusing an earlier capture of it.
    fn capture(&mut self, depth: usize, col: usize, ty: DataType) -> BExpr {
        let k = match self
            .captures
            .iter()
            .position(|c| c.0 == depth && c.1 == col)
        {
            Some(k) => k,
            None => {
                self.captures.push((depth, col, ty));
                self.captures.len() - 1
            }
        };
        BExpr::Outer(k, ty)
    }

    /// A name this query does not have, in the enclosing queries: the
    /// nearest level that has it wins, as in SQL.
    fn resolve_outer(&mut self, table: Option<&str>, name: &str) -> Result<Option<BExpr>> {
        for d in 0..self.outer.len() {
            let level = &self.outer[d];
            match resolve_in(&level.cols, &level.visible, table, name) {
                Ok(i) => {
                    let ty = level.cols[i].ty;
                    return Ok(Some(self.capture(d + 1, i, ty)));
                }
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Column `i` of this query's row as an expression: in the
    /// post-aggregation part of a grouped query, the group column it is.
    fn col_expr(&self, i: usize) -> Result<BExpr> {
        match &self.agg {
            None => Ok(BExpr::Col(i)),
            Some(scope) => match scope.group_bound.iter().position(|g| *g == BExpr::Col(i)) {
                Some(g) => Ok(BExpr::Col(g)),
                None => Err(Error::sql(
                    "42803",
                    format!(
                        "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                        self.cols[i].name
                    ),
                )),
            },
        }
    }

    /// Plan `q` as a subquery of this query, used as `kind`.
    fn subquery(&mut self, q: &Select, kind: SubKind, test: Option<BExpr>) -> Result<BExpr> {
        let Some(planner) = self.planner else {
            return Err(not_supported_subquery());
        };
        let mut outer = vec![Level {
            cols: self.cols.clone(),
            visible: self.visible.clone(),
        }];
        outer.extend(self.outer.iter().cloned());
        let params = std::mem::take(&mut self.params);
        let mut out = planner.plan_sub(q, outer, params)?;
        self.params = out.params;
        let p = &mut out.plan;
        if kind != SubKind::Exists && p.columns.len() != 1 {
            return Err(Error::sql("42601", "subquery must return only one column"));
        }
        let col_ty = p.columns[0].ty;
        let ty = match kind {
            SubKind::Scalar => col_ty,
            _ => Some(DataType::Bool),
        };
        if let Some(x) = &test {
            // Type a parameter before checking: an untyped one reads as text.
            self.note_param(x, col_ty);
            let x_ty = self.bound_type(x);
            if let (Some(a), Some(c)) = (x_ty, col_ty) {
                if a != c {
                    return Err(Error::sql(
                        "42804",
                        format!("operator does not exist: {a:?} = {c:?} (IN subquery)"),
                    ));
                }
            }
        }
        // A scalar subquery needs its first two rows (the second is an
        // error), EXISTS its first.
        let enough = match kind {
            SubKind::Scalar => Some(2),
            SubKind::Exists => Some(1),
            _ => None,
        };
        // An aggregate without GROUP BY has one row already.
        let one_row = p.agg.as_ref().is_some_and(|a| a.group_by.is_empty());
        if let (Some(n), false) = (enough, one_row) {
            match &p.limit {
                None => p.limit = Some(BExpr::Const(Value::Int(n))),
                Some(BExpr::Const(Value::Int(l))) if *l > n => {
                    p.limit = Some(BExpr::Const(Value::Int(n)))
                }
                _ => {}
            }
        }
        let args = self.args(&out.captures)?;
        let id = self.subplans.len();
        self.subplans.push(SubPlan {
            plan: out.plan,
            kind,
            name: String::new(),
        });
        Ok(BExpr::Sub(Box::new(SubExpr { id, args, test, ty })))
    }

    /// The expressions, in this query, of what a subquery captured: this
    /// query's own columns at depth 1, captures of its own beyond.
    fn args(&mut self, captures: &[(usize, usize, DataType)]) -> Result<Vec<BExpr>> {
        captures
            .iter()
            .map(|&(d, i, ty)| {
                if d == 1 {
                    self.col_expr(i)
                } else {
                    Ok(self.capture(d - 1, i, ty))
                }
            })
            .collect()
    }
}

fn is_not_found(e: &Error) -> bool {
    matches!(e.sqlstate(), "42703" | "42P01")
}

fn resolve_in(
    cols: &[ScopeCol],
    visible: &[usize],
    table: Option<&str>,
    name: &str,
) -> Result<usize> {
    // Innermost scope first: a subquery's own table shadows an outer
    // table of the same name, as in SQL.
    for &scope in visible.iter().rev() {
        let here = |c: &ScopeCol| c.scope == scope;
        if let Some(t) = table {
            if !cols.iter().any(|c| here(c) && c.table == t) {
                continue;
            }
        }
        let mut found = None;
        for (i, c) in cols.iter().enumerate() {
            if here(c) && c.name == name && table.is_none_or(|t| c.table == t) {
                if found.is_some() {
                    return Err(Error::sql(
                        "42702",
                        format!("column reference \"{name}\" is ambiguous"),
                    ));
                }
                found = Some(i);
            }
        }
        if let Some(i) = found {
            return Ok(i);
        }
        if table.is_some() {
            break; // the table is here, the column is not
        }
    }
    if let Some(t) = table {
        let shown = |c: &ScopeCol| visible.contains(&c.scope);
        if !cols.iter().any(|c| shown(c) && c.table == t) {
            return Err(Error::sql(
                "42P01",
                format!("missing FROM-clause entry for table \"{t}\""),
            ));
        }
    }
    Err(Error::sql(
        "42703",
        format!("column \"{name}\" does not exist"),
    ))
}

impl Binder<'_> {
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
            // AND-ed conditions of WHERE that can be joins are flattened
            // into semi- and anti-joins before binding (docs/loopdb/21);
            // every other subquery is run by the executor (docs/loopdb/24).
            Expr::ScalarSubquery(q) => self.subquery(q, SubKind::Scalar, None)?,
            Expr::Exists(q) => self.subquery(q, SubKind::Exists, None)?,
            Expr::InSubquery {
                expr,
                query,
                negated,
            } => {
                let x = self.bind(expr)?;
                let sub = self.subquery(query, SubKind::In, Some(x))?;
                if *negated {
                    BExpr::Not(Box::new(sub))
                } else {
                    sub
                }
            }
            Expr::Literal(v) => BExpr::Const(v.clone()),
            Expr::Param(n) => {
                if self.params.len() < *n {
                    self.params.resize(*n, None);
                }
                BExpr::Param(n - 1)
            }
            Expr::Column { table, name } => match self.resolve(table.as_deref(), name) {
                Ok(i) => self.col_expr(i)?,
                // Not here: an enclosing query's column (correlation).
                Err(e) if is_not_found(&e) => match self.resolve_outer(table.as_deref(), name)? {
                    Some(x) => x,
                    None => return Err(e),
                },
                Err(e) => return Err(e),
            },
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
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => self.bind_case(operand.as_deref(), whens, otherwise.as_deref())?,
            Expr::Func {
                name,
                args,
                star,
                distinct,
            } => {
                if let Some(func) = agg_func(name, *star) {
                    let func = match (func, distinct) {
                        (_, false) => func,
                        (AggFunc::Count, true) => AggFunc::CountDistinct,
                        (_, true) => {
                            return Err(Error::sql(
                                "0A000",
                                format!("{name}(DISTINCT) is not supported, only count(DISTINCT)"),
                            ))
                        }
                    };
                    return self.bind_aggregate(func, args);
                }
                if *distinct {
                    return Err(Error::sql(
                        "42809",
                        format!("DISTINCT specified, but {name} is not an aggregate function"),
                    ));
                }
                let f = match name.as_str() {
                    "coalesce" => Scalar::Coalesce,
                    "lower" => Scalar::Lower,
                    "upper" => Scalar::Upper,
                    "length" | "char_length" => Scalar::Length,
                    "abs" => Scalar::Abs,
                    "substr" | "substring" => Scalar::Substr,
                    _ => {
                        return Err(Error::sql(
                            "42883",
                            format!("function {name}() does not exist"),
                        ))
                    }
                };
                let want = match f {
                    Scalar::Coalesce => 1..=usize::MAX,
                    Scalar::Substr => 2..=3,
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
                    Scalar::Lower | Scalar::Upper | Scalar::Length | Scalar::Substr => {
                        Some(DataType::Text)
                    }
                    Scalar::Abs => Some(DataType::Int),
                    Scalar::Coalesce => bound.iter().find_map(|b| self.bound_type(b)),
                };
                for (k, b) in bound.iter().enumerate() {
                    // substr's start and count are integers.
                    let ty = if f == Scalar::Substr && k > 0 {
                        Some(DataType::Int)
                    } else {
                        arg_ty
                    };
                    self.note_param(b, ty);
                }
                BExpr::Func(f, bound)
            }
        })
    }

    /// Every branch has one type (as in PostgreSQL, where `CASE WHEN c
    /// THEN 1 ELSE 'a' END` is an error); NULL and parameters take it.
    fn bind_case(
        &mut self,
        operand: Option<&Expr>,
        whens: &[(Expr, Expr)],
        otherwise: Option<&Expr>,
    ) -> Result<BExpr> {
        let mut branches = Vec::new();
        for (cond, then) in whens {
            let c = match operand {
                Some(x) => self.bind(&Expr::Binary {
                    op: BinOp::Eq,
                    left: Box::new(x.clone()),
                    right: Box::new(cond.clone()),
                })?,
                None => self.bind(cond)?,
            };
            self.note_param(&c, Some(DataType::Bool));
            branches.push((c, self.bind(then)?));
        }
        let otherwise = match otherwise {
            Some(e) => self.bind(e)?,
            None => BExpr::Const(Value::Null),
        };
        let mut ty: Option<DataType> = None;
        for v in branches.iter().map(|(_, t)| t).chain([&otherwise]) {
            if matches!(v, BExpr::Param(_)) {
                continue;
            }
            match (ty, self.bound_type(v)) {
                (Some(a), Some(b)) if a != b => {
                    return Err(Error::sql(
                        "42804",
                        format!("CASE types {} and {} cannot be matched", a.name(), b.name()),
                    ))
                }
                (None, t) => ty = t,
                _ => {}
            }
        }
        for v in branches.iter().map(|(_, t)| t).chain([&otherwise]) {
            self.note_param(v, ty);
        }
        Ok(BExpr::Case(branches, Box::new(otherwise)))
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
        AggFunc::CountStar | AggFunc::Count | AggFunc::CountDistinct | AggFunc::Sum => {
            Some(DataType::Int)
        }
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
            Scalar::Lower | Scalar::Upper | Scalar::Substr => Some(DataType::Text),
            Scalar::Length | Scalar::Abs => Some(DataType::Int),
            Scalar::Coalesce => args.iter().find_map(|a| expr_type(a, col, params)),
        },
        BExpr::Cast(_, ty) => Some(*ty),
        BExpr::Outer(_, ty) => Some(*ty),
        BExpr::Sub(s) => s.ty,
        BExpr::Case(branches, otherwise) => branches
            .iter()
            .map(|(_, t)| t)
            .chain([&**otherwise])
            .filter(
                |v| !matches!(v, BExpr::Param(i) if params.get(*i).copied().flatten().is_none()),
            )
            .find_map(|v| expr_type(v, col, params)),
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

/// Columns of the combined row that executing `p` reads: every
/// condition, access path bound and join key of every table, and the
/// outputs, sort keys, group keys and aggregate arguments. With
/// aggregation, the outputs, HAVING and ORDER BY read the grouped rows
/// (keys, then aggregates), not the combined row.
pub(super) fn columns_read(p: &SelectPlan) -> Vec<bool> {
    let mut need = vec![false; p.width];
    let mut mark = |e: &BExpr| visit_cols(e, &mut |c| need[c] = true);
    for s in &p.sources {
        s.on.iter().chain(&s.filters).for_each(&mut mark);
        if let Access::Key {
            eq, lower, upper, ..
        } = &s.access
        {
            eq.iter().for_each(&mut mark);
            lower.iter().chain(upper).for_each(|(_, e)| mark(e));
        }
        match &s.method {
            JoinMethod::NestedLoop => {}
            JoinMethod::Hash {
                outer,
                inner,
                build_filter,
            } => {
                build_filter.iter().for_each(&mut mark);
                for &o in outer {
                    mark(&BExpr::Col(o));
                }
                for &i in inner {
                    mark(&BExpr::Col(s.offset + i));
                }
            }
            JoinMethod::Merge {
                outer,
                inner,
                build_filter,
            } => {
                build_filter.iter().for_each(&mut mark);
                mark(&BExpr::Col(*outer));
                mark(&BExpr::Col(s.offset + inner));
            }
        }
    }
    match &p.agg {
        Some(a) => {
            a.group_by.iter().for_each(&mut mark);
            a.aggs
                .iter()
                .filter_map(|a| a.arg.as_ref())
                .for_each(&mut mark);
        }
        None => {
            p.outputs.iter().for_each(&mut mark);
            p.having.iter().for_each(&mut mark);
            for (k, _) in &p.order {
                if let SortKey::Expr(e) = k {
                    mark(e);
                }
            }
        }
    }
    need
}

/// Largest column position referenced by `e`, if any.
fn max_col(e: &BExpr) -> Option<usize> {
    let mut m: Option<usize> = None;
    visit_cols(e, &mut |i| m = Some(m.map_or(i, |x| x.max(i))));
    m
}

pub(super) fn visit_cols(e: &BExpr, f: &mut dyn FnMut(usize)) {
    match e {
        BExpr::Col(i) => f(*i),
        BExpr::Const(_) | BExpr::Param(_) | BExpr::Outer(..) => {}
        // A subquery reads this row through its arguments.
        BExpr::Sub(s) => s.args.iter().chain(&s.test).for_each(|a| visit_cols(a, f)),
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
        BExpr::Case(branches, otherwise) => {
            for (c, v) in branches {
                visit_cols(c, f);
                visit_cols(v, f);
            }
            visit_cols(otherwise, f);
        }
    }
}

// ------------------------------------------------------------- access paths

/// Every access path `table` (columns from `offset`) could use: each key
/// (primary key, secondary indexes) that some conjunct can drive, then a
/// full scan. A conjunct can drive a key range if its other side only uses
/// `known` columns (of tables joined before this one), constants or
/// parameters. `for_order`: also offer whole-index scans, which read no
/// fewer rows but return them in index order (ORDER BY ... LIMIT, or a
/// merge join's outer side).
///
/// The planner keeps the cheapest by cost (`cost.rs`); ties go to the
/// earlier candidate, so to an index over the full scan.
pub(super) fn access_candidates(
    table: &TableDef,
    offset: usize,
    conjuncts: &[BExpr],
    for_order: bool,
    known_col: &dyn Fn(usize) -> bool,
) -> Vec<Access> {
    let known = |e: &BExpr| {
        let mut all = true;
        visit_cols(e, &mut |c| all &= known_col(c));
        all
    };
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
pub(super) fn load_stats<'a>(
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
pub(super) fn prune_dominated(
    table: &TableDef,
    settings: &cost::Settings,
    cands: &mut Vec<Access>,
) {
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

/// Conditions on this table alone (no outer column): what a hash or merge
/// join can apply once, while reading the table. A LEFT JOIN's WHERE
/// conjuncts are not among them: they filter after null-extension, and an
/// inner row they reject still counts as a match.
pub(super) fn local_conds(src: &Source) -> Vec<BExpr> {
    let own = src.offset..src.offset + src.table.columns.len();
    let local = |c: &&BExpr| {
        let mut all = true;
        visit_cols(c, &mut |i| all &= own.contains(&i));
        all
    };
    let mut v: Vec<BExpr> = src.on.iter().filter(local).cloned().collect();
    if src.kind == JoinKind::Inner {
        v.extend(src.filters.iter().filter(local).cloned());
    }
    v
}

/// `outer_col = inner_col` conjuncts usable as join keys: `(position in the
/// combined row, column of this table)`, the outer column `known` (of a
/// table joined before). Same type on both sides only: then `Value`
/// equality is SQL `=`, so hashing and sorting by the raw values never
/// miss a match.
pub(super) fn equi_keys(
    src: &Source,
    usable: &[BExpr],
    types: &[DataType],
    known: &dyn Fn(usize) -> bool,
) -> Vec<(usize, usize)> {
    let inner = src.offset..src.offset + src.table.columns.len();
    let mut keys: Vec<(usize, usize)> = Vec::new();
    for c in usable {
        let BExpr::Bin(BinOp::Eq, l, r) = c else {
            continue;
        };
        let (BExpr::Col(a), BExpr::Col(b)) = (&**l, &**r) else {
            continue;
        };
        let (o, i) = if inner.contains(b) && known(*a) {
            (*a, *b)
        } else if inner.contains(a) && known(*b) {
            (*b, *a)
        } else {
            continue;
        };
        if types[o] == types[i] && !keys.iter().any(|&(_, x)| x == i - src.offset) {
            keys.push((o, i - src.offset));
        }
    }
    keys
}

/// Every way to join `src` (not the first table) to the rows before it
/// (whose columns are `known`): nested loop over each of `nested` (access
/// paths that may use outer columns), then hash and merge joins over each
/// path that reads the table once. A merge join is only valid if the
/// first table is read in its outer key's order (`merges_valid`); the
/// caller checks.
pub(super) fn join_candidates(
    src: &Source,
    usable: &[BExpr],
    types: &[DataType],
    settings: &cost::Settings,
    known: &dyn Fn(usize) -> bool,
    nested: Vec<Access>,
) -> Vec<(JoinMethod, Access)> {
    let mut out: Vec<(JoinMethod, Access)> = nested
        .into_iter()
        .map(|a| (JoinMethod::NestedLoop, a))
        .collect();
    let keys = equi_keys(src, usable, types, known);
    if keys.is_empty() {
        return out;
    }
    let build_filter = local_conds(src);
    let mut once = access_candidates(&src.table, src.offset, &build_filter, false, &|_| false);
    prune_dominated(&src.table, settings, &mut once);
    for a in once {
        out.push((
            JoinMethod::Hash {
                outer: keys.iter().map(|k| k.0).collect(),
                inner: keys.iter().map(|k| k.1).collect(),
                build_filter: build_filter.clone(),
            },
            a.clone(),
        ));
        for &(o, i) in &keys {
            out.push((
                JoinMethod::Merge {
                    outer: o,
                    inner: i,
                    build_filter: build_filter.clone(),
                },
                a.clone(),
            ));
        }
    }
    out
}

/// The path for a single-table UPDATE or DELETE: the cheapest scan.
fn choose_dml_access(
    tx: &impl PageRead,
    env: &PlanEnv,
    table: &TableDef,
    conjuncts: &[BExpr],
) -> Result<Access> {
    let mut cands = access_candidates(table, 0, conjuncts, false, &|_| false);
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

/// The order a scan returns rows in: `(key columns, eq_len, ranged)`. Rows
/// come in key-column order (table column numbers); the first `eq_len`
/// are fixed by `=`; `ranged`: the column after them is bounded (so that
/// one has no NULLs). A table without a primary key has no key columns:
/// its full scan is in hidden row id order.
pub fn scan_order(t: &TableDef, access: &Access) -> (Vec<usize>, usize, bool) {
    match access {
        Access::FullScan => (t.pk.clone(), 0, false),
        Access::Key {
            index,
            eq,
            lower,
            upper,
        } => {
            // An index entry is `index key ++ primary key`.
            let mut cols = match index {
                None => Vec::new(),
                Some(i) => t.indexes[*i].columns.clone(),
            };
            cols.extend(&t.pk);
            (cols, eq.len(), lower.is_some() || upper.is_some())
        }
    }
}

/// Does `access` return the rows of `t` in ascending order of column `c`
/// (NULLs anywhere: a join key that is NULL matches nothing)?
pub fn scan_ordered_by(t: &TableDef, access: &Access, c: usize) -> bool {
    let (key_cols, eq_len, _) = scan_order(t, access);
    let eq_len = eq_len.min(key_cols.len());
    key_cols[..eq_len].contains(&c) || key_cols.get(eq_len) == Some(&c)
}

/// Every merge join's outer rows arrive in key order. Rows reach a join
/// level in the order the first table produced them (no join method
/// reorders its outer side), so it is enough that the first table's scan
/// is ordered by the key.
pub fn merges_valid(p: &SelectPlan) -> bool {
    p.sources.iter().all(|src| match &src.method {
        JoinMethod::Merge { outer, .. } => {
            let first = &p.sources[0];
            (first.offset..first.offset + first.table.columns.len()).contains(outer)
                && scan_ordered_by(&first.table, &first.access, *outer - first.offset)
        }
        _ => true,
    })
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
pub(super) fn order_satisfied(p: &SelectPlan, grouped: bool) -> bool {
    if p.order.is_empty() {
        return true;
    }
    if p.sources.len() != 1 || grouped {
        return false;
    }
    let src = &p.sources[0];
    let t = &src.table;
    let (key_cols, eq_len, ranged) = scan_order(t, &src.access);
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
            let mut stats = cost::Stats::new();
            match &p.kind {
                PlanKind::Select(s) => plan_stats(tx, env, s, &mut stats)?,
                PlanKind::Update(u) => load_stats(tx, env, [&u.table], &mut stats)?,
                PlanKind::Delete(d) => load_stats(tx, env, [&d.table], &mut stats)?,
                _ => {}
            }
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
            scope: 0,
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

fn not_supported_subquery() -> Error {
    Error::sql(
        "0A000",
        "subqueries are not supported in INSERT, UPDATE or DELETE",
    )
}

/// A subquery condition of WHERE, to become a semi-join (`EXISTS`, `IN`)
/// or an anti-join (`NOT EXISTS`, `NOT IN`).
struct SubLink<'a> {
    query: &'a Select,
    anti: bool,
    /// `x` of `x IN (SELECT y ...)`.
    test: Option<&'a Expr>,
}

fn ast_conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Binary {
            op: BinOp::And,
            left,
            right,
        } => {
            ast_conjuncts(left, out);
            ast_conjuncts(right, out);
        }
        e => out.push(e),
    }
}

fn sublink(mut e: &Expr) -> Option<SubLink<'_>> {
    // NOT NOT EXISTS is EXISTS: a subquery condition is TRUE or FALSE,
    // never NULL, for EXISTS. For IN, `NOT (x IN (...))` is `x NOT IN`.
    let mut negated = false;
    while let Expr::Unary {
        op: UnOp::Not,
        expr,
    } = e
    {
        negated = !negated;
        e = expr;
    }
    match e {
        Expr::Exists(query) => Some(SubLink {
            query,
            anti: negated,
            test: None,
        }),
        Expr::InSubquery {
            expr,
            query,
            negated: n,
        } => Some(SubLink {
            query,
            anti: negated != *n,
            test: Some(expr),
        }),
        _ => None,
    }
}

/// The subqueries a semi- or anti-join can run: one table (not a
/// subquery or a `WITH` name), no grouping, no aggregate (`EXISTS (SELECT
/// count(*) ...)` is always TRUE), no LIMIT, no WITH; for IN, one output
/// column. The others are run by the executor.
fn flattenable(l: &SubLink, ctes: &dyn SubPlanner) -> bool {
    let q = l.query;
    let Some(from) = &q.from else {
        return false;
    };
    let aggregate = q
        .items
        .iter()
        .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)));
    from.joins.is_empty()
        && from.first.query.is_none()
        && ctes.cte(&from.first.name).is_none()
        && q.with.is_empty()
        && q.group_by.is_empty()
        && q.having.is_none()
        && q.limit.is_none()
        && q.offset.is_none()
        && !aggregate
        && (l.test.is_none()
            || (q.items.len() == 1 && matches!(q.items[0], SelectItem::Expr { .. })))
}

/// Plans the subqueries of one query level: with the statement's
/// planning context and the `WITH` names visible at this level (the
/// innermost first).
struct Planner<'a, T: PageRead> {
    tx: &'a T,
    env: &'a PlanEnv,
    ctes: Vec<Rc<CteDef>>,
    count: &'a PlanCount,
    /// Of the query this plans subqueries for.
    depth: usize,
}

impl<T: PageRead> SubPlanner for Planner<'_, T> {
    fn plan_sub(
        &self,
        q: &Select,
        outer: Vec<Level>,
        params: Vec<Option<DataType>>,
    ) -> Result<SubOut> {
        plan_query(
            self.tx,
            q,
            self.env,
            outer,
            params,
            &self.ctes,
            self.count,
            self.depth + 1,
        )
    }

    fn cte(&self, name: &str) -> Option<Rc<CteDef>> {
        self.ctes.iter().find(|c| c.name == name).cloned()
    }

    fn rows(&self, p: &SelectPlan) -> Result<f64> {
        let mut stats = cost::Stats::new();
        load_source_stats(self.tx, self.env, &p.sources, &mut stats)?;
        Ok(cost::select_costs(p, &stats, &self.env.settings).top_rows)
    }
}

/// The statistics of `sources`' tables; a subquery in FROM gets made-up
/// ones with its estimated row count (and no column statistics).
pub(super) fn load_source_stats(
    tx: &impl PageRead,
    env: &PlanEnv,
    sources: &[Source],
    stats: &mut cost::Stats,
) -> Result<()> {
    for s in sources {
        match &s.derived {
            None => load_stats(tx, env, [&s.table], stats)?,
            Some(d) => {
                stats.insert(
                    s.table.name.clone(),
                    std::sync::Arc::new(super::stats::TableStats {
                        rows: d.rows.max(1.0).round() as u64,
                        pages: 0,
                        columns: Vec::new(),
                    }),
                );
            }
        }
    }
    Ok(())
}

/// `load_source_stats` for `p` and all its subplans.
fn plan_stats(
    tx: &impl PageRead,
    env: &PlanEnv,
    p: &SelectPlan,
    stats: &mut cost::Stats,
) -> Result<()> {
    load_source_stats(tx, env, &p.sources, stats)?;
    for sp in &p.subplans {
        plan_stats(tx, env, &sp.plan, stats)?;
    }
    Ok(())
}

fn plan_select(tx: &impl PageRead, s: &Select, env: &PlanEnv) -> Result<Plan> {
    let count = PlanCount(std::cell::Cell::new(0));
    let out = plan_query(tx, s, env, Vec::new(), Vec::new(), &[], &count, 0)?;
    debug_assert!(out.captures.is_empty(), "a top-level query has no outer");
    let columns = out.plan.columns.clone();
    Ok(Plan {
        kind: PlanKind::Select(out.plan),
        columns,
        params: out.params,
    })
}

/// A subquery in FROM, planned; its source is filled in once the binder
/// of the query it is in exists.
struct PendingDerived {
    source: usize,
    sub: SubOut,
    rows: f64,
}

/// Plan `s`, a query whose enclosing queries are `outer` (nearest first;
/// empty at the top), with the statement's parameter types so far and the
/// `WITH` names of the enclosing queries; `depth` query levels deep.
#[allow(clippy::too_many_arguments)]
fn plan_query<T: PageRead>(
    tx: &T,
    s: &Select,
    env: &PlanEnv,
    outer: Vec<Level>,
    params: Vec<Option<DataType>>,
    ctes: &[Rc<CteDef>],
    count: &PlanCount,
    depth: usize,
) -> Result<SubOut> {
    count.0.set(count.0.get() + 1);
    if depth > MAX_QUERY_DEPTH || count.0.get() > MAX_QUERY_LEVELS {
        return Err(too_complex());
    }
    // 0. WITH: each name is visible in the later ones and in the query.
    let mut visible_ctes: Vec<Rc<CteDef>> = ctes.to_vec();
    let mut own = HashSet::new();
    for c in &s.with {
        if !own.insert(c.name.clone()) {
            return Err(Error::sql(
                "42712",
                format!("WITH query name \"{}\" specified more than once", c.name),
            ));
        }
        let def = Rc::new(CteDef {
            name: c.name.clone(),
            columns: c.columns.clone(),
            query: (*c.query).clone(),
            scope: visible_ctes.clone(),
            outer_len: outer.len(),
        });
        visible_ctes.insert(0, def);
    }
    let planner = Planner {
        tx,
        env,
        ctes: visible_ctes,
        count,
        depth,
    };
    let mut params = params;

    // 1. FROM: load tables (or plan subqueries), build the combined row layout.
    let mut sources = Vec::new();
    let mut scope = Vec::new();
    let mut aliases = HashSet::new();
    let mut pending: Vec<PendingDerived> = Vec::new();
    if let Some(from) = &s.from {
        let refs = std::iter::once((JoinKind::Inner, &from.first, None))
            .chain(from.joins.iter().map(|j| (j.kind, &j.table, j.on.as_ref())));
        for (kind, tref, on) in refs {
            let alias = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
            if !aliases.insert(alias.clone()) {
                return Err(Error::sql(
                    "42712",
                    format!("table name \"{alias}\" specified more than once"),
                ));
            }
            // A subquery in FROM, or a WITH name: planned with this
            // query's enclosing queries, not with this query's other FROM
            // tables (no LATERAL).
            let cte = if tref.query.is_none() {
                planner.cte(&tref.name)
            } else {
                None
            };
            // A WITH query sees the enclosing levels of the query that has
            // the WITH, which are the last `outer_len` of this query's.
            let derived = match (&tref.query, &cte) {
                (Some(q), _) => Some((&**q, &tref.columns, &planner.ctes, 0)),
                (None, Some(c)) => {
                    Some((&c.query, &c.columns, &c.scope, outer.len() - c.outer_len))
                }
                (None, None) => None,
            };
            let def = match derived {
                None => catalog::require_table(tx, &tref.name)?,
                Some((q, names, scope_ctes, skip)) => {
                    let mut sub = plan_query(
                        tx,
                        q,
                        env,
                        outer[skip..].to_vec(),
                        params,
                        scope_ctes,
                        count,
                        depth + 1,
                    )?;
                    params = sub.params.clone();
                    for c in &mut sub.captures {
                        c.0 += skip;
                    }
                    let def = derived_table(&alias, &sub.plan, names)?;
                    // A WITH name renamed by the reference: `FROM c AS x (a)`.
                    let def = if cte.is_some() && !tref.columns.is_empty() {
                        rename_columns(def, &tref.columns, &alias)?
                    } else {
                        def
                    };
                    let rows = planner.rows(&sub.plan)?;
                    pending.push(PendingDerived {
                        source: sources.len(),
                        sub,
                        rows,
                    });
                    def
                }
            };
            let offset = scope.len();
            scope.extend(table_scope(&def, &alias));
            sources.push((def, alias, offset, kind, on));
        }
    }
    // 1b. Subqueries that are AND-ed conditions of WHERE become semi- and
    //     anti-joins after the FROM tables (docs/loopdb/21) when they are
    //     simple enough: their table gets columns in the row like any
    //     other, in its own scope. The others stay in WHERE, run by the
    //     executor (docs/loopdb/24).
    //     An uncorrelated `x IN (SELECT ...)` that is not that simple
    //     (GROUP BY, a join, ...) becomes a semi-join too, with the
    //     subquery as a source like a FROM subquery (docs/loopdb/25).
    let mut where_rest: Vec<&Expr> = Vec::new();
    let mut links: Vec<SubLink> = Vec::new();
    let mut in_links: Vec<(&Expr, SubOut, f64)> = Vec::new();
    if let Some(f) = &s.filter {
        let mut conj = Vec::new();
        ast_conjuncts(f, &mut conj);
        for c in conj {
            match sublink(c) {
                Some(l) if s.from.is_some() && flattenable(&l, &planner) => links.push(l),
                Some(SubLink {
                    query,
                    anti: false,
                    test: Some(x),
                }) if s.from.is_some()
                    && matches!(query.items.as_slice(), [SelectItem::Expr { .. }]) =>
                {
                    // This query's columns as the nearest enclosing level:
                    // a subquery that reads them is correlated, and stays
                    // a subplan.
                    let mut levels = vec![Level {
                        cols: scope.clone(),
                        visible: vec![0],
                    }];
                    levels.extend(outer.iter().cloned());
                    let saved = params.clone();
                    let mut sub = plan_query(
                        tx,
                        query,
                        env,
                        levels,
                        params,
                        &planner.ctes,
                        count,
                        depth + 1,
                    )?;
                    if sub.captures.iter().any(|c| c.0 == 1) {
                        params = saved;
                        where_rest.push(c);
                        continue;
                    }
                    params = sub.params.clone();
                    for c in &mut sub.captures {
                        c.0 -= 1;
                    }
                    let rows = planner.rows(&sub.plan)?;
                    in_links.push((x, sub, rows));
                }
                _ => where_rest.push(c),
            }
        }
    }
    let mut sub_sources = Vec::new();
    for (k, l) in links.iter().enumerate() {
        let tref = &l.query.from.as_ref().expect("checked").first;
        let def = catalog::require_table(tx, &tref.name)?;
        let alias = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
        let offset = scope.len();
        scope.extend(table_scope(&def, &alias).into_iter().map(|mut c| {
            c.scope = k + 1;
            c
        }));
        sub_sources.push((def, alias, offset));
    }
    let mut in_sources = Vec::new();
    for (j, (_, sub, _)) in in_links.iter().enumerate() {
        // PostgreSQL's name for it in EXPLAIN.
        let alias = "ANY_subquery".to_string();
        let def = derived_table(&alias, &sub.plan, &[])?;
        let offset = scope.len();
        scope.extend(table_scope(&def, &alias).into_iter().map(|mut c| {
            c.scope = links.len() + j + 1;
            c
        }));
        in_sources.push((def, alias, offset));
    }
    let width = scope.len();
    let mut b = Binder::new(scope);
    b.outer = outer;
    b.planner = Some(&planner);
    b.params = params;
    // The subqueries in FROM become subplans of this query; what they read
    // of the enclosing queries, this query reads too.
    let mut derived_of: Vec<Option<Derived>> = vec![None; sources.len()];
    for p in pending {
        let args = p
            .sub
            .captures
            .iter()
            .map(|&(d, i, ty)| b.capture(d, i, ty))
            .collect();
        let id = b.subplans.len();
        let unique = unique_outputs(&p.sub.plan);
        b.subplans.push(SubPlan {
            plan: p.sub.plan,
            kind: SubKind::Rows,
            name: sources[p.source].1.clone(),
        });
        derived_of[p.source] = Some(Derived {
            id,
            args,
            rows: p.rows,
            unique,
        });
    }

    // 2. ON clauses (bound against all columns up to and including their table).
    let mut planned: Vec<Source> = Vec::new();
    for ((def, alias, offset, kind, on), derived) in sources.into_iter().zip(derived_of) {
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
            derived,
            offset,
            kind,
            method: JoinMethod::NestedLoop,
            access: Access::FullScan,
            on: on_conj,
            filters: Vec::new(),
        });
    }
    // The subqueries' conditions, as the ON clause of their join. Names
    // resolve in the subquery first, then in the outer query
    // (correlation): `WHERE EXISTS (SELECT 1 FROM o WHERE o.c = c.id)`.
    for (k, ((def, alias, offset), l)) in sub_sources.into_iter().zip(&links).enumerate() {
        let inner = vec![0, k + 1];
        let mut on = Vec::new();
        if let Some(test) = l.test {
            let SelectItem::Expr { expr: item, .. } = &l.query.items[0] else {
                unreachable!("checked")
            };
            b.visible = vec![0];
            let x = b.bind(test)?;
            b.visible = inner.clone();
            let y = b.bind(item)?;
            // Type parameters before checking: an untyped one reads as text.
            b.note_param(&x, b.bound_type(&y));
            b.note_param(&y, b.bound_type(&x));
            let (tx_, ty_) = (b.bound_type(&x), b.bound_type(&y));
            if let (Some(a), Some(c)) = (tx_, ty_) {
                if a != c {
                    return Err(Error::sql(
                        "42804",
                        format!("operator does not exist: {a:?} = {c:?} (IN subquery)"),
                    ));
                }
            }
            let eq = BExpr::Bin(BinOp::Eq, Box::new(y.clone()), Box::new(x.clone()));
            let non_null = |e: &BExpr, srcs: &[Source], sub: Option<(&TableDef, usize)>| {
                let BExpr::Col(i) = e else { return false };
                let col_ok = |t: &TableDef, at: usize| {
                    t.columns[*i - at].not_null || t.pk.contains(&(*i - at))
                };
                match sub {
                    Some((t, at)) => (at..at + t.columns.len()).contains(i) && col_ok(t, at),
                    None => srcs.iter().any(|s| {
                        s.kind == JoinKind::Inner
                            && (s.offset..s.offset + s.table.columns.len()).contains(i)
                            && col_ok(&s.table, s.offset)
                    }),
                }
            };
            // NOT IN is NULL, so never TRUE, when the outer value is NULL
            // and the subquery has a row, or when the subquery has a NULL
            // and no match: an anti-join must count those rows as
            // matches. Without NULLs it is a plain anti-join on `=`.
            if l.anti && !(non_null(&x, &planned, None) && non_null(&y, &[], Some((&def, offset))))
            {
                let or = |a: BExpr, c: BExpr| BExpr::Bin(BinOp::Or, Box::new(a), Box::new(c));
                on.push(or(
                    or(eq, BExpr::IsNull(Box::new(y), false)),
                    BExpr::IsNull(Box::new(x), false),
                ));
            } else {
                on.push(eq);
            }
        }
        b.visible = inner;
        if let Some(w) = &l.query.filter {
            if contains_aggregate(w) {
                return Err(Error::sql(
                    "42803",
                    "aggregate functions are not allowed in WHERE",
                ));
            }
            let e = b.bind(w)?;
            b.note_param(&e, Some(DataType::Bool));
            split_conjuncts(e, &mut on);
        }
        b.visible = vec![0];
        planned.push(Source {
            table: def,
            alias,
            derived: None,
            offset,
            kind: if l.anti {
                JoinKind::Anti
            } else {
                JoinKind::Semi
            },
            method: JoinMethod::NestedLoop,
            access: Access::FullScan,
            on,
            filters: Vec::new(),
        });
    }

    // The `IN` subqueries run as sources: `x = y` is the ON clause of
    // their semi-join; each may read the enclosing queries (not this one).
    for ((def, alias, offset), (test, sub, rows)) in in_sources.into_iter().zip(in_links) {
        let args = sub
            .captures
            .iter()
            .map(|&(d, i, ty)| b.capture(d, i, ty))
            .collect();
        let y_ty = sub.plan.columns[0].ty;
        let unique = unique_outputs(&sub.plan);
        let id = b.subplans.len();
        b.subplans.push(SubPlan {
            plan: sub.plan,
            kind: SubKind::Rows,
            name: alias.clone(),
        });
        b.visible = vec![0];
        let x = b.bind(test)?;
        b.note_param(&x, y_ty);
        if let (Some(a), Some(c)) = (b.bound_type(&x), y_ty) {
            if a != c {
                return Err(Error::sql(
                    "42804",
                    format!("operator does not exist: {a:?} = {c:?} (IN subquery)"),
                ));
            }
        }
        let eq = BExpr::Bin(BinOp::Eq, Box::new(BExpr::Col(offset)), Box::new(x));
        planned.push(Source {
            table: def,
            alias,
            derived: Some(Derived {
                id,
                args,
                rows,
                unique,
            }),
            offset,
            kind: JoinKind::Semi,
            method: JoinMethod::NestedLoop,
            access: Access::FullScan,
            on: vec![eq],
            filters: Vec::new(),
        });
    }

    // 3. WHERE: split into conjuncts, push each to the earliest level that
    //    has all its columns.
    let mut residual = Vec::new();
    for f in where_rest {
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

    // 4. Aggregation.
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

    // 5. Output list.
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
                        if !b.cols.iter().any(|c| c.scope == 0 && &c.table == t) {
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
                    if c.scope == 0 && only.as_ref().is_none_or(|t| &c.table == t) {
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

    // 6. ORDER BY: output position (`ORDER BY 2`), output alias, or expression.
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
        vectorized: false,
        decode: None,
        subplans: std::mem::take(&mut b.subplans),
    };

    // 7. Rewrites (`rewrite.rs`): the same query, cheaper to plan and run.
    if env.settings.enable_rewrites {
        super::rewrite::rewrite(&mut plan, &input_types);
    }

    // 8. Join order, join methods and access paths, by cost
    //    (`join_order.rs`): ORDER BY and LIMIT are known now, and they
    //    change which choice is cheapest.
    super::join_order::choose(tx, env, &mut plan, grouped, &input_types)?;

    // 9. Which executor (`vector.rs`).
    plan.vectorized = env.settings.enable_vectorized && super::vector::supports(&plan);
    if env.settings.enable_vectorized {
        plan.decode = Some(columns_read(&plan));
    }
    Ok(SubOut {
        plan,
        params: b.params,
        captures: b.captures,
    })
}

/// The table a subquery in FROM is read as: its output columns, named by
/// `names` first to last (the others keep theirs). Its name cannot be a
/// catalog table's, so its made-up statistics never mix with a table's.
fn derived_table(alias: &str, p: &SelectPlan, names: &[String]) -> Result<TableDef> {
    // Unique across a statement's query levels too (EXPLAIN keeps all
    // their statistics in one map).
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let columns = p
        .columns
        .iter()
        .map(|c| catalog::Column {
            name: c.name.clone(),
            ty: c.ty.unwrap_or(DataType::Text),
            not_null: false,
        })
        .collect();
    let def = TableDef {
        name: format!("{alias}\0{n}"),
        columns,
        pk: Vec::new(),
        root: 0,
        indexes: Vec::new(),
        next_rowid: 0,
        owner: String::new(),
    };
    rename_columns(def, names, alias)
}

fn rename_columns(mut def: TableDef, names: &[String], alias: &str) -> Result<TableDef> {
    if names.len() > def.columns.len() {
        return Err(Error::sql(
            "42P10",
            format!(
                "table \"{alias}\" has {} columns available but {} columns specified",
                def.columns.len(),
                names.len()
            ),
        ));
    }
    for (c, n) in def.columns.iter_mut().zip(names) {
        c.name = n.clone();
    }
    Ok(def)
}

fn and_all(mut v: Vec<BExpr>) -> BExpr {
    let first = v.remove(0);
    v.into_iter().fold(first, |acc, e| {
        BExpr::Bin(BinOp::And, Box::new(acc), Box::new(e))
    })
}
