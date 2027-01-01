//! SQL layer: text → tokens → AST → bound plan → rows.
//!
//! | Module    | Responsibility |
//! |-----------|----------------|
//! | `lexer`   | characters → tokens |
//! | `parser`  | tokens → AST (recursive descent + Pratt) |
//! | `authz`   | who may run a statement; GRANT / REVOKE |
//! | `catalog` | table/index definitions in the catalog B+tree |
//! | `plan`    | name resolution, parameter types, access paths |
//! | `exec`    | expression evaluation, scans, joins, aggregates, DML |
//! | `cost`    | cost model: what each access path, sort and join costs |
//! | `join_order` | join order, methods and access paths by cost (subset DP) |
//! | `rewrite` | equivalent, cheaper queries: folding, outer join simplification, equivalence classes, join removal |
//! | `vector`  | vectorized execution of single-table SELECTs (batches of typed columns) |
//! | `explain` | plan → text |
//! | `session` | transaction state machine (what a connection sees) |
//! | `stats`   | ANALYZE statistics and row-count estimates |
//! | `subquery` | running subqueries that are not joins: scalar, EXISTS, IN, FROM |
//! | `value`   | values, row encoding, memcomparable key encoding |

pub mod ast;
pub mod authz;
pub mod catalog;
pub mod cost;
pub mod exec;
mod explain;
mod join_order;
pub mod lexer;
pub mod parser;
pub mod plan;
mod rewrite;
pub mod session;
pub mod stats;
mod subquery;
pub mod value;
mod vector;

pub use authz::Identity;
pub use plan::ColumnInfo;
pub use session::{Description, Outcome, QueryResult, Session};
pub use value::{DataType, Value};
