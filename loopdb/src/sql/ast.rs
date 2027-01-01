//! Abstract syntax tree produced by the parser.
//!
//! The AST is purely syntactic: names are unresolved strings. The planner
//! (`plan.rs`) resolves them against the catalog.

use super::value::{DataType, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnSpec>,
        /// Table-level `PRIMARY KEY (a, b)`; merged with column-level ones.
        primary_key: Vec<String>,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        if_not_exists: bool,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
        on_conflict_do_nothing: bool,
        returning: Vec<SelectItem>,
    },
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
        returning: Vec<SelectItem>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
        returning: Vec<SelectItem>,
    },
    Select(Box<Select>),
    Explain(Box<Statement>),
    Begin,
    Commit,
    Rollback,
    Set {
        name: String,
        value: String,
    },
    Show {
        name: String,
    },
    /// `GRANT privileges ON ... TO users` / `REVOKE ... FROM users`.
    /// `privileges` is a set of `authz` bits.
    Grant {
        revoke: bool,
        privileges: u8,
        target: GrantTarget,
        users: Vec<String>,
    },
    /// `ANALYZE [table]`: collect planner statistics (see `stats`). Without
    /// a table: every table the user owns.
    Analyze {
        table: Option<String>,
    },
    /// An empty statement (`""` or `";"`); PostgreSQL answers with
    /// EmptyQueryResponse. JDBC's `isValid()` sends one.
    Empty,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GrantTarget {
    Tables(Vec<String>),
    /// There is one database per server; its name is not checked.
    Database,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub primary_key: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// `WITH name [(a, b)] AS (SELECT ...), ...`: names the FROM clauses of
    /// this query and of its subqueries can use like tables.
    pub with: Vec<Cte>,
    pub items: Vec<SelectItem>,
    pub from: Option<From>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

/// One `name (columns) AS (query)` of a `WITH` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    /// Column names; empty means the query's own output names.
    pub columns: Vec<String>,
    pub query: Box<Select>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct From {
    pub first: TableRef,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    /// The table (or `WITH` name); for a subquery in FROM, its alias.
    pub name: String,
    pub alias: Option<String>,
    /// `(SELECT ...) AS name`: a derived table.
    pub query: Option<Box<Select>>,
    /// `AS name (a, b)`: new names for the columns, first to last.
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    /// Each outer row once if some inner row matches (`EXISTS`, `IN`);
    /// never written in FROM, made from a subquery (docs/loopdb/21).
    Semi,
    /// Each outer row if no inner row matches (`NOT EXISTS`, `NOT IN`).
    Anti,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
    /// `None` for `CROSS JOIN` / comma joins.
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

impl BinOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        )
    }

    /// `a op b` == `b flip(op) a`.
    pub fn flip(self) -> BinOp {
        match self {
            BinOp::Lt => BinOp::Gt,
            BinOp::LtEq => BinOp::GtEq,
            BinOp::Gt => BinOp::Lt,
            BinOp::GtEq => BinOp::LtEq,
            other => other,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            BinOp::Concat => "||",
            BinOp::Eq => "=",
            BinOp::NotEq => "<>",
            BinOp::Lt => "<",
            BinOp::LtEq => "<=",
            BinOp::Gt => ">",
            BinOp::GtEq => ">=",
            BinOp::And => "AND",
            BinOp::Or => "OR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value),
    Column {
        table: Option<String>,
        name: String,
    },
    /// `$1`, `$2`, ... (1-based, as in PostgreSQL).
    Param(usize),
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT ...)` (docs/loopdb/21).
    InSubquery {
        expr: Box<Expr>,
        query: Box<Select>,
        negated: bool,
    },
    /// `EXISTS (SELECT ...)`; `NOT EXISTS` is `Unary { Not, Exists }`.
    Exists(Box<Select>),
    /// `(SELECT ...)` as a value: parsed so that the error can say what
    /// is not supported.
    ScalarSubquery(Box<Select>),
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    /// Function call; `star` is true for `count(*)`, `distinct` for
    /// `count(DISTINCT x)`.
    Func {
        name: String,
        args: Vec<Expr>,
        star: bool,
        distinct: bool,
    },
    Cast {
        expr: Box<Expr>,
        ty: DataType,
    },
    /// `CASE [operand] WHEN a THEN b ... [ELSE c] END`.
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
}
