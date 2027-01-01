//! Who may run a statement. See docs/loopdb/13-privileges.md.
//!
//! The model is a small part of PostgreSQL's:
//!
//! | who | may |
//! |-----|-----|
//! | superuser (marked in the auth file) | everything |
//! | owner of a table (whoever created it) | everything on that table, and GRANT/REVOKE on it |
//! | anyone else | what was granted: `SELECT`, `INSERT`, `UPDATE`, `DELETE` on a table, `CREATE` on the database |
//!
//! Grants live in the catalog, so they are transactional like DDL: a GRANT
//! in a rolled-back transaction never happened.
//!
//! Without an auth file there is no authentication, so there is nothing to
//! authorize either: every session is a superuser ("trust", as in PostgreSQL).

use std::sync::Arc;

use super::ast::{Expr, GrantTarget, Select, SelectItem, Statement};
use super::catalog;
use crate::auth::Users;
use crate::error::{Error, Result};
use crate::store::{PageRead, PageWrite};

pub const SELECT: u8 = 1;
pub const INSERT: u8 = 2;
pub const UPDATE: u8 = 4;
pub const DELETE: u8 = 8;
/// On the database: may create tables.
pub const CREATE: u8 = 16;
pub const ALL_TABLE: u8 = SELECT | INSERT | UPDATE | DELETE;

pub fn privilege_name(bit: u8) -> &'static str {
    match bit {
        SELECT => "SELECT",
        INSERT => "INSERT",
        UPDATE => "UPDATE",
        DELETE => "DELETE",
        _ => "CREATE",
    }
}

/// The user a session runs as.
#[derive(Clone)]
pub struct Identity {
    pub name: String,
    pub superuser: bool,
    /// The accounts that exist; `None` without an auth file (any name goes).
    pub accounts: Option<Arc<Users>>,
}

impl Identity {
    /// No authentication: every session may do everything.
    pub fn trusted(name: &str) -> Identity {
        Identity {
            name: name.to_string(),
            superuser: true,
            accounts: None,
        }
    }
}

fn denied(table: &str) -> Error {
    Error::sql("42501", format!("permission denied for table {table}"))
}

fn not_owner(table: &str) -> Error {
    Error::sql("42501", format!("must be owner of table {table}"))
}

/// What `id` holds on `table`, through ownership or grants.
fn held<T: PageRead>(tx: &T, id: &Identity, table: &str) -> Result<Option<u8>> {
    Ok(match catalog::get_table(tx, table)? {
        None => None, // the planner reports the missing table
        Some(def) if def.owner == id.name => Some(ALL_TABLE),
        Some(_) => Some(catalog::get_privileges(tx, table, &id.name)?),
    })
}

fn need<T: PageRead>(tx: &T, id: &Identity, table: &str, privileges: u8) -> Result<()> {
    match held(tx, id, table)? {
        Some(have) if have & privileges != privileges => Err(denied(table)),
        _ => Ok(()),
    }
}

fn need_owner<T: PageRead>(tx: &T, id: &Identity, table: &str) -> Result<()> {
    match catalog::get_table(tx, table)? {
        Some(def) if def.owner != id.name => Err(not_owner(table)),
        _ => Ok(()),
    }
}

/// True if evaluating `e` reads a column. PostgreSQL then requires SELECT:
/// `UPDATE t SET n = 0 WHERE secret = 'x'` would otherwise reveal, through
/// the row count, which rows hold `secret = 'x'`.
fn reads_columns(e: &Expr) -> bool {
    match e {
        Expr::Column { .. } => true,
        Expr::Literal(_) | Expr::Param(_) => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            reads_columns(expr)
        }
        Expr::Binary { left, right, .. } => reads_columns(left) || reads_columns(right),
        Expr::InList { expr, list, .. } => reads_columns(expr) || list.iter().any(reads_columns),
        Expr::Between {
            expr, low, high, ..
        } => reads_columns(expr) || reads_columns(low) || reads_columns(high),
        Expr::Like { expr, pattern, .. } => reads_columns(expr) || reads_columns(pattern),
        Expr::Func { args, star, .. } => *star || args.iter().any(reads_columns),
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            operand.as_deref().is_some_and(reads_columns)
                || whens
                    .iter()
                    .any(|(c, t)| reads_columns(c) || reads_columns(t))
                || otherwise.as_deref().is_some_and(reads_columns)
        }
        // A subquery reads its tables (and maybe the outer row).
        Expr::InSubquery { .. } | Expr::Exists(_) | Expr::ScalarSubquery(_) => true,
    }
}

/// The subqueries directly inside `e`.
fn subqueries<'a>(e: &'a Expr, out: &mut Vec<&'a Select>) {
    match e {
        Expr::Column { .. } | Expr::Literal(_) | Expr::Param(_) => {}
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            subqueries(expr, out)
        }
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => {
            subqueries(left, out);
            subqueries(right, out);
        }
        Expr::InList { expr, list, .. } => {
            subqueries(expr, out);
            list.iter().for_each(|x| subqueries(x, out));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            for x in [expr, low, high] {
                subqueries(x, out);
            }
        }
        Expr::Func { args, .. } => args.iter().for_each(|x| subqueries(x, out)),
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            let parts = whens.iter().flat_map(|(c, t)| [c, t]);
            for x in operand
                .as_deref()
                .into_iter()
                .chain(parts)
                .chain(otherwise.as_deref())
            {
                subqueries(x, out);
            }
        }
        Expr::InSubquery { expr, query, .. } => {
            subqueries(expr, out);
            out.push(query);
        }
        Expr::Exists(q) | Expr::ScalarSubquery(q) => out.push(q),
    }
}

/// Tables read by the subqueries in `exprs`, at any depth; `ctes` are the
/// `WITH` names visible there (not tables).
fn subquery_tables<'a>(
    exprs: impl IntoIterator<Item = &'a Expr>,
    ctes: &[&'a str],
    out: &mut Vec<&'a str>,
) {
    let mut subs = Vec::new();
    for e in exprs {
        subqueries(e, &mut subs);
    }
    for q in subs {
        select_tables(q, ctes, out);
    }
}

fn item_exprs(items: &[SelectItem]) -> impl Iterator<Item = &Expr> {
    items.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    })
}

/// Every table `s` reads: its FROM clause, and the tables of every
/// subquery anywhere in it (`WHERE EXISTS (SELECT 1 FROM secret ...)`
/// reads `secret`, so it needs SELECT on `secret`), in FROM and in `WITH`
/// queries too. A FROM name that is a visible `WITH` name (`ctes`, or
/// one of `s`'s own) is that query, not a table: its tables count
/// instead. Every `WITH` query counts, used or not.
fn select_tables<'a>(s: &'a Select, ctes: &[&'a str], out: &mut Vec<&'a str>) {
    let mut scope: Vec<&'a str> = ctes.to_vec();
    for c in &s.with {
        // Each sees the names before it, not itself (no RECURSIVE).
        select_tables(&c.query, &scope, out);
        scope.push(&c.name);
    }
    if let Some(f) = &s.from {
        for t in std::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)) {
            match &t.query {
                Some(q) => select_tables(q, &scope, out),
                None if scope.contains(&t.name.as_str()) => {}
                None => out.push(&t.name),
            }
        }
    }
    let exprs = item_exprs(&s.items)
        .chain(
            s.from
                .iter()
                .flat_map(|f| f.joins.iter().filter_map(|j| j.on.as_ref())),
        )
        .chain(&s.filter)
        .chain(&s.group_by)
        .chain(&s.having)
        .chain(s.order_by.iter().map(|o| &o.expr))
        .chain(&s.limit)
        .chain(&s.offset);
    subquery_tables(exprs, &scope, out);
}

/// Refuse `stmt` if `id` may not run it. Called inside the statement's
/// transaction, so it sees the grants of that snapshot.
pub fn check<T: PageRead>(tx: &T, id: &Identity, stmt: &Statement) -> Result<()> {
    if id.superuser {
        return Ok(());
    }
    let returns = |r: &[SelectItem]| if r.is_empty() { 0 } else { SELECT };
    // Subqueries in a DML statement read their tables.
    let mut read = Vec::new();
    match stmt {
        Statement::Insert {
            rows, returning, ..
        } => subquery_tables(
            rows.iter().flatten().chain(item_exprs(returning)),
            &[],
            &mut read,
        ),
        Statement::Update {
            assignments,
            filter,
            returning,
            ..
        } => subquery_tables(
            assignments
                .iter()
                .map(|(_, e)| e)
                .chain(filter)
                .chain(item_exprs(returning)),
            &[],
            &mut read,
        ),
        Statement::Delete {
            filter, returning, ..
        } => subquery_tables(filter.iter().chain(item_exprs(returning)), &[], &mut read),
        _ => {}
    }
    for t in read {
        need(tx, id, t, SELECT)?;
    }
    match stmt {
        Statement::Select(s) => {
            let mut tables = Vec::new();
            select_tables(s, &[], &mut tables);
            for t in tables {
                need(tx, id, t, SELECT)?;
            }
            Ok(())
        }
        Statement::Insert {
            table, returning, ..
        } => need(tx, id, table, INSERT | returns(returning)),
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let reads = filter.is_some() || assignments.iter().any(|(_, e)| reads_columns(e));
            let select = if reads { SELECT } else { returns(returning) };
            need(tx, id, table, UPDATE | select)
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let select = if filter.is_some() {
                SELECT
            } else {
                returns(returning)
            };
            need(tx, id, table, DELETE | select)
        }
        Statement::Explain(inner) => check(tx, id, inner),
        // Checked even when the table exists already, as in PostgreSQL:
        // otherwise IF NOT EXISTS would tell who may not create what exists.
        Statement::CreateTable { .. } => {
            if catalog::get_database_privileges(tx, &id.name)? & CREATE == 0 {
                return Err(Error::sql("42501", "permission denied to create tables"));
            }
            Ok(())
        }
        Statement::CreateIndex { table, .. } | Statement::DropTable { name: table, .. } => {
            need_owner(tx, id, table)
        }
        // Statistics hold values of the table (the MCVs, the histogram
        // bounds), so only the owner collects them, as in PostgreSQL. A bare
        // ANALYZE is allowed: it skips the tables the user does not own.
        Statement::Analyze { table: Some(t) } => need_owner(tx, id, t),
        Statement::Analyze { table: None } => Ok(()),
        Statement::Grant { target, .. } => match target {
            GrantTarget::Database => Err(Error::sql(
                "42501",
                "only a superuser may grant on the database",
            )),
            GrantTarget::Tables(tables) => {
                for t in tables {
                    need_owner(tx, id, t)?;
                }
                Ok(())
            }
        },
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Set { .. }
        | Statement::Show { .. }
        | Statement::Empty => Ok(()),
    }
}

/// Run a GRANT or REVOKE (already checked).
pub fn execute_grant<T: PageWrite>(tx: &mut T, id: &Identity, stmt: &Statement) -> Result<String> {
    let Statement::Grant {
        revoke,
        privileges,
        target,
        users,
    } = stmt
    else {
        unreachable!("not a GRANT");
    };
    if let Some(accounts) = &id.accounts {
        if let Some(u) = users.iter().find(|u| !accounts.contains(u)) {
            return Err(Error::sql("42704", format!("role \"{u}\" does not exist")));
        }
    }
    let apply = |old: u8| {
        if *revoke {
            old & !privileges
        } else {
            old | privileges
        }
    };
    match target {
        GrantTarget::Database => {
            for u in users {
                let old = catalog::get_database_privileges(tx, u)?;
                catalog::set_database_privileges(tx, u, apply(old))?;
            }
        }
        GrantTarget::Tables(tables) => {
            for t in tables {
                catalog::require_table(tx, t)?;
                for u in users {
                    let old = catalog::get_privileges(tx, t, u)?;
                    catalog::set_privileges(tx, t, u, apply(old))?;
                }
            }
        }
    }
    Ok(if *revoke { "REVOKE" } else { "GRANT" }.into())
}
