//! A client session: transaction state machine + statement execution.
//!
//! ```text
//!            BEGIN                    first write
//!   Idle ───────────► InRead ───────────────────────► InWrite
//!    ▲  ◄───────────    │  (snapshot unchanged?        │
//!    │  COMMIT/ROLLBACK │   else 40001 → Failed)       │
//!    │                  │ error                        │ error
//!    │                  ▼                              ▼
//!    └──────────────── Failed ◄────────────────────────┘
//!        ROLLBACK/COMMIT          (only ROLLBACK/COMMIT accepted: 25P02)
//! ```
//!
//! * **Autocommit** (Idle): each statement runs in its own transaction: a
//!   read snapshot for SELECT, the writer slot for everything else.
//! * **Explicit transaction**: BEGIN takes a read snapshot. The first write
//!   upgrades to the single writer, which is only safe if nobody committed
//!   since the snapshot was taken; otherwise the transaction fails with
//!   40001 (serialization_failure) and the client retries. This is exactly
//!   SQLite's `SQLITE_BUSY_SNAPSHOT` rule, and it is what makes every
//!   loopdb transaction serializable. See docs/loopdb/07-sql-layer.md §7.

use super::ast::Statement;
use super::authz::{self, Identity};
use super::catalog;
use super::cost::{PlanEnv, Settings};
use super::exec;
use super::join_order::MAX_DP_TABLES;
use super::parser::parse_sql;
use super::plan::{plan_with, ColumnInfo, Plan, PlanKind};
use super::value::{DataType, Value};
use crate::db::{Database, ReadTxn, WriteTxn};
use crate::error::{Error, Result};
use crate::store::{PageRead, PageWrite};

pub const SERVER_VERSION: &str = "16.0 (loopdb 0.2)";

enum TxnState {
    Idle,
    /// After BEGIN, before the first statement that touches data. The snapshot
    /// is taken by that statement, as in PostgreSQL: a transaction that starts
    /// with a write has read nothing and cannot conflict with anyone.
    Begun,
    InRead(ReadTxn),
    InWrite(WriteTxn),
    Failed,
}

/// What a statement produced, besides rows sent to the sink.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// CommandComplete tag, e.g. `SELECT 3`, `INSERT 0 1`, `BEGIN`.
    Command(String),
    /// The statement was empty.
    Empty,
}

/// Columns and parameter types of a statement, for Describe.
#[derive(Debug, Clone, Default)]
pub struct Description {
    pub params: Vec<Option<DataType>>,
    pub columns: Vec<ColumnInfo>,
}

/// Result of a statement run through `Session::query` (tests, tools).
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
    pub tag: Outcome,
}

pub struct Session {
    db: Database,
    state: TxnState,
    identity: Identity,
    /// Planner settings (`SET enable_seqscan = off` ...) and decoded
    /// statistics, per session.
    env: PlanEnv,
}

fn is_write(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::CreateTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropTable { .. }
            | Statement::Grant { .. }
            | Statement::Analyze { .. }
    )
}

/// The planner switch called `name` (PostgreSQL's names).
fn planner_flag<'a>(s: &'a mut Settings, name: &str) -> Option<&'a mut bool> {
    match name {
        "enable_seqscan" => Some(&mut s.enable_seqscan),
        "enable_indexscan" => Some(&mut s.enable_indexscan),
        "enable_sort" => Some(&mut s.enable_sort),
        "enable_nestloop" => Some(&mut s.enable_nestloop),
        "enable_hashjoin" => Some(&mut s.enable_hashjoin),
        "enable_mergejoin" => Some(&mut s.enable_mergejoin),
        // loopdb only (docs/loopdb/20).
        "enable_rewrites" => Some(&mut s.enable_rewrites),
        // loopdb only (docs/loopdb/22).
        "enable_vectorized" => Some(&mut s.enable_vectorized),
        _ => None,
    }
}

/// A boolean setting as PostgreSQL spells it: `on`/`off`, `true`/`false`,
/// `yes`/`no`, `1`/`0`, quoted or not, any case.
fn parse_bool(name: &str, value: &str) -> Result<bool> {
    let v = value.trim().trim_matches('\'').trim().to_ascii_lowercase();
    match v.as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(Error::sql(
            "22023",
            format!("parameter \"{name}\" requires a Boolean value"),
        )),
    }
}

/// `join_collapse_limit`: how many leading inner joins the planner may
/// reorder (1 = as written). PostgreSQL allows more than 8 with a
/// genetic search beyond `geqo_threshold`; loopdb's exact search stops
/// at `join_order::MAX_DP_TABLES`.
fn parse_collapse_limit(name: &str, value: &str) -> Result<usize> {
    let v = value.trim().trim_matches('\'').trim();
    match v.parse::<usize>() {
        Ok(n) if (1..=MAX_DP_TABLES).contains(&n) => Ok(n),
        _ => Err(Error::sql(
            "22023",
            format!(
                "{v} is outside the valid range for parameter \"{name}\" (1 .. {MAX_DP_TABLES})"
            ),
        )),
    }
}

fn show_value(name: &str) -> Result<&'static str> {
    Ok(match name {
        "server_version" => SERVER_VERSION,
        "server_encoding" | "client_encoding" => "UTF8",
        "transaction_isolation" | "default_transaction_isolation" => "serializable",
        "standard_conforming_strings" | "integer_datetimes" => "on",
        "datestyle" => "ISO, MDY",
        "timezone" => "UTC",
        "max_identifier_length" => "63",
        "transaction_read_only" => "off",
        _ => {
            return Err(Error::sql(
                "42704",
                format!("unrecognized configuration parameter \"{name}\""),
            ))
        }
    })
}

impl Session {
    /// A session without authentication: a superuser (see `authz`).
    pub fn new(db: Database) -> Session {
        Session::with_identity(db, Identity::trusted("loopdb"))
    }

    pub fn with_identity(db: Database, identity: Identity) -> Session {
        // The planner costs page misses against the real cache size.
        let env = PlanEnv {
            settings: Settings {
                cache_pages: db.cache_pages() as u64,
                ..Settings::default()
            },
            stats: Default::default(),
        };
        Session {
            db,
            state: TxnState::Idle,
            identity,
            env,
        }
    }

    pub fn database(&self) -> Database {
        self.db.clone()
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// ReadyForQuery status byte: `I` idle, `T` in transaction, `E` failed.
    pub fn status(&self) -> u8 {
        match self.state {
            TxnState::Idle => b'I',
            TxnState::Begun | TxnState::InRead(_) | TxnState::InWrite(_) => b'T',
            TxnState::Failed => b'E',
        }
    }

    /// True while this session owns the database's single writer slot.
    pub fn holds_writer(&self) -> bool {
        matches!(self.state, TxnState::InWrite(_))
    }

    /// Abort whatever transaction is open (used when the connection dies).
    pub fn abort(&mut self) {
        self.state = TxnState::Idle;
    }

    /// Parse exactly one statement (extended protocol `Parse`).
    pub fn parse_one(sql: &str) -> Result<Statement> {
        let mut v = parse_sql(sql)?;
        if v.len() > 1 {
            return Err(Error::sql(
                "42601",
                "cannot insert multiple commands into a prepared statement",
            ));
        }
        Ok(v.pop().unwrap())
    }

    /// Parameter and result column types, without executing.
    pub fn describe(&mut self, stmt: &Statement) -> Result<Description> {
        if self.db.is_broken() {
            return Err(Error::Broken);
        }
        match stmt {
            Statement::Show { name } => Ok(Description {
                params: Vec::new(),
                columns: vec![ColumnInfo {
                    name: name.clone(),
                    ty: Some(DataType::Text),
                }],
            }),
            Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Set { .. }
            | Statement::Grant { .. }
            | Statement::Analyze { .. }
            | Statement::Empty => Ok(Description::default()),
            _ => {
                let id = &self.identity;
                let settings = &self.env;
                let p = match &self.state {
                    TxnState::InRead(r) => checked_plan(r, id, settings, stmt),
                    TxnState::InWrite(w) => checked_plan(w, id, settings, stmt),
                    TxnState::Idle | TxnState::Begun | TxnState::Failed => {
                        checked_plan(&self.db.begin_read(), id, settings, stmt)
                    }
                }?;
                Ok(Description {
                    params: p.params,
                    columns: p.columns,
                })
            }
        }
    }

    /// Execute one statement. Result rows go to `sink` *after* `on_columns`
    /// has been called with the row layout (the wire protocol sends
    /// RowDescription there).
    pub fn execute(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        on_columns: &mut dyn FnMut(&[ColumnInfo]) -> Result<()>,
        sink: exec::Sink,
    ) -> Result<Outcome> {
        // A thread panicked mid-change: answer nothing from that memory.
        if self.db.is_broken() {
            return Err(Error::Broken);
        }
        // Transaction control first.
        match stmt {
            Statement::Begin => {
                // Inside a transaction PostgreSQL only warns; we do the same
                // by keeping the current transaction.
                match self.state {
                    TxnState::Failed => return Err(aborted()),
                    TxnState::Idle => self.state = TxnState::Begun,
                    _ => {}
                }
                return Ok(Outcome::Command("BEGIN".into()));
            }
            Statement::Commit => {
                let state = std::mem::replace(&mut self.state, TxnState::Idle);
                return match state {
                    TxnState::InWrite(w) => w.commit().map(|_| Outcome::Command("COMMIT".into())),
                    // COMMIT of a failed transaction rolls back, like PostgreSQL.
                    TxnState::Failed => Ok(Outcome::Command("ROLLBACK".into())),
                    _ => Ok(Outcome::Command("COMMIT".into())),
                };
            }
            Statement::Rollback => {
                let state = std::mem::replace(&mut self.state, TxnState::Idle);
                if let TxnState::InWrite(w) = state {
                    w.rollback()?; // discards its pages
                }
                return Ok(Outcome::Command("ROLLBACK".into()));
            }
            _ => {}
        }
        if matches!(self.state, TxnState::Failed) {
            return Err(aborted());
        }
        let result = self.execute_inner(stmt, params, on_columns, sink);
        if result.is_err() && !matches!(self.state, TxnState::Idle) {
            // Any error inside an explicit transaction aborts it; the writer
            // slot and private pages are released right away.
            let state = std::mem::replace(&mut self.state, TxnState::Failed);
            if let TxnState::InWrite(w) = state {
                // The client may act on this error (a duplicate key means
                // "already done"), so what caused it must be durable first.
                w.rollback()?;
            }
        }
        result
    }

    fn execute_inner(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        on_columns: &mut dyn FnMut(&[ColumnInfo]) -> Result<()>,
        sink: exec::Sink,
    ) -> Result<Outcome> {
        match stmt {
            Statement::Empty => return Ok(Outcome::Empty),
            Statement::Set { name, value } => {
                // Planner switches, as in PostgreSQL; other settings
                // (sent by drivers on connect) are accepted and ignored.
                // Unlike PostgreSQL, SET is not undone by ROLLBACK.
                if let Some(flag) = planner_flag(&mut self.env.settings, name) {
                    *flag = parse_bool(name, value)?;
                } else if name == "join_collapse_limit" {
                    self.env.settings.join_collapse_limit = parse_collapse_limit(name, value)?;
                }
                return Ok(Outcome::Command("SET".into()));
            }
            Statement::Show { name } => {
                let on_off = |b: bool| if b { "on" } else { "off" };
                let mut settings = self.env.settings;
                let limit;
                let v = if let Some(flag) = planner_flag(&mut settings, name) {
                    on_off(*flag)
                } else if name == "join_collapse_limit" {
                    limit = settings.join_collapse_limit.to_string();
                    limit.as_str()
                } else if name == "is_superuser" {
                    if self.identity.superuser {
                        "on"
                    } else {
                        "off"
                    }
                } else {
                    show_value(name)?
                };
                on_columns(&[ColumnInfo {
                    name: name.clone(),
                    ty: Some(DataType::Text),
                }])?;
                sink(vec![Value::Text(v.into())])?;
                return Ok(Outcome::Command("SHOW".into()));
            }
            _ => {}
        }

        if is_write(stmt) {
            if matches!(self.state, TxnState::Begun) {
                self.state = TxnState::InWrite(self.db.begin_write()?);
            }
            // Upgrade an explicit read transaction to the writer.
            if let TxnState::InRead(r) = &self.state {
                let w = self.db.begin_write()?;
                if w.snapshot().mx != r.snapshot().mx {
                    // Wait for the other commit, so that a retry sees it.
                    w.rollback()?;
                    return Err(Error::sql(
                        "40001",
                        "could not serialize access due to concurrent update",
                    ));
                }
                self.state = TxnState::InWrite(w);
            }
            let id = &self.identity;
            let settings = &self.env;
            match &mut self.state {
                TxnState::InWrite(w) => {
                    run_write_stmt(w, id, settings, stmt, params, on_columns, sink)
                }
                TxnState::Idle => {
                    let mut w = self.db.begin_write()?;
                    let result =
                        run_write_stmt(&mut w, id, settings, stmt, params, on_columns, sink);
                    match result {
                        Ok(out) => w.commit().map(|()| out),
                        Err(e) => {
                            w.rollback()?; // see execute(): errors wait too
                            Err(e)
                        }
                    }
                }
                _ => unreachable!(),
            }
        } else {
            if matches!(self.state, TxnState::Begun) {
                self.state = TxnState::InRead(self.db.begin_read());
            }
            let id = &self.identity;
            let settings = &self.env;
            match &self.state {
                TxnState::InRead(r) => {
                    run_read_stmt(r, id, settings, stmt, params, on_columns, sink)
                }
                TxnState::InWrite(w) => {
                    run_read_stmt(w, id, settings, stmt, params, on_columns, sink)
                }
                TxnState::Idle => run_read_stmt(
                    &self.db.begin_read(),
                    id,
                    settings,
                    stmt,
                    params,
                    on_columns,
                    sink,
                ),
                TxnState::Begun | TxnState::Failed => unreachable!(),
            }
        }
    }

    /// Run every statement in `sql` and collect results (simple-query style:
    /// stops at the first error).
    pub fn query(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.query_with(sql, &[])
    }

    pub fn query_with(&mut self, sql: &str, params: &[Value]) -> Result<Vec<QueryResult>> {
        let mut out = Vec::new();
        for stmt in parse_sql(sql)? {
            let mut columns = Vec::new();
            let mut rows = Vec::new();
            let tag = self.execute(
                &stmt,
                params,
                &mut |c| {
                    columns = c.to_vec();
                    Ok(())
                },
                &mut |r| {
                    rows.push(r);
                    Ok(())
                },
            )?;
            out.push(QueryResult { columns, rows, tag });
        }
        Ok(out)
    }
}

fn aborted() -> Error {
    Error::sql(
        "25P02",
        "current transaction is aborted, commands ignored until end of transaction block",
    )
}

/// Plan `stmt` if `id` may run it. The check comes first, in the same
/// transaction: a denied statement learns nothing from the planner.
fn checked_plan<T: PageRead>(
    tx: &T,
    id: &Identity,
    settings: &PlanEnv,
    stmt: &Statement,
) -> Result<Plan> {
    authz::check(tx, id, stmt)?;
    let mut p = plan_with(tx, stmt, settings)?;
    if let PlanKind::CreateTable { def, .. } = &mut p.kind {
        def.owner = id.name.clone();
    }
    Ok(p)
}

fn run_write_stmt<T: PageWrite>(
    tx: &mut T,
    id: &Identity,
    settings: &PlanEnv,
    stmt: &Statement,
    params: &[Value],
    on_columns: &mut dyn FnMut(&[ColumnInfo]) -> Result<()>,
    sink: exec::Sink,
) -> Result<Outcome> {
    if let Statement::Grant { .. } = stmt {
        authz::check(tx, id, stmt)?;
        on_columns(&[])?;
        return authz::execute_grant(tx, id, stmt).map(Outcome::Command);
    }
    if let Statement::Analyze { table } = stmt {
        authz::check(tx, id, stmt)?;
        on_columns(&[])?;
        let tables = match table {
            Some(t) => vec![catalog::require_table(tx, t)?],
            // PostgreSQL skips, with a warning, what the user may not
            // analyze; loopdb skips silently (no NOTICE messages yet).
            None => catalog::list_tables(tx)?
                .into_iter()
                .filter(|t| id.superuser || t.owner == id.name)
                .collect(),
        };
        for t in &tables {
            exec::analyze(tx, t)?;
        }
        return Ok(Outcome::Command("ANALYZE".into()));
    }
    let p = checked_plan(tx, id, settings, stmt)?;
    on_columns(&p.columns)?;
    run_write(tx, &p, params, sink)
}

fn run_read_stmt<T: PageRead>(
    tx: &T,
    id: &Identity,
    settings: &PlanEnv,
    stmt: &Statement,
    params: &[Value],
    on_columns: &mut dyn FnMut(&[ColumnInfo]) -> Result<()>,
    sink: exec::Sink,
) -> Result<Outcome> {
    let p = checked_plan(tx, id, settings, stmt)?;
    on_columns(&p.columns)?;
    check_params(&p, params)?;
    match &p.kind {
        PlanKind::Select(s) => {
            let n = exec::execute_select(tx, s, params, sink)?;
            Ok(Outcome::Command(format!("SELECT {n}")))
        }
        PlanKind::Explain(lines) => {
            for l in lines {
                sink(vec![Value::Text(l.clone())])?;
            }
            Ok(Outcome::Command("EXPLAIN".into()))
        }
        _ => unreachable!("write plan on the read path"),
    }
}

fn check_params(p: &Plan, params: &[Value]) -> Result<()> {
    if params.len() < p.params.len() {
        return Err(Error::sql(
            "08P01",
            format!(
                "statement needs {} parameters but {} were supplied",
                p.params.len(),
                params.len()
            ),
        ));
    }
    Ok(())
}

fn run_write<T: PageWrite>(
    tx: &mut T,
    p: &Plan,
    params: &[Value],
    sink: exec::Sink,
) -> Result<Outcome> {
    check_params(p, params)?;
    let tag = match &p.kind {
        PlanKind::Insert(i) => format!("INSERT 0 {}", exec::execute_insert(tx, i, params, sink)?),
        PlanKind::Update(u) => format!("UPDATE {}", exec::execute_update(tx, u, params, sink)?),
        PlanKind::Delete(d) => format!("DELETE {}", exec::execute_delete(tx, d, params, sink)?),
        PlanKind::CreateTable { def, if_not_exists } => {
            exec::create_table(tx, def, *if_not_exists)?;
            "CREATE TABLE".into()
        }
        PlanKind::CreateIndex {
            table,
            name,
            columns,
            unique,
            if_not_exists,
        } => {
            exec::create_index(tx, table, name, columns, *unique, *if_not_exists)?;
            "CREATE INDEX".into()
        }
        PlanKind::DropTable { name, if_exists } => {
            exec::drop_table(tx, name, *if_exists)?;
            "DROP TABLE".into()
        }
        PlanKind::Select(_) | PlanKind::Explain(_) => unreachable!("read plan on the write path"),
    };
    Ok(Outcome::Command(tag))
}
