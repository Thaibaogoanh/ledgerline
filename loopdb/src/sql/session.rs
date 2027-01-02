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
//! * **Optimistic** (`set_optimistic`, for transactions begun afterwards):
//!   the first write does not take the writer slot. The transaction writes
//!   private pages on its snapshot (`InSpec`), while the session logs each
//!   statement with a digest of what the client saw. COMMIT takes the slot:
//!   if nobody committed since the snapshot the pages are committed as
//!   they are; otherwise the log is replayed on the latest state, and
//!   committed only if every statement gives the same result (else 40001).
//!   The slot is then held for the replay only, never across a network
//!   round trip. See docs/loopdb/26-optimistic-transactions.md.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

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
use crate::page::PageId;
use crate::store::{PageRead, PageRef, PageWrite};

pub const SERVER_VERSION: &str = "16.0 (loopdb 0.2)";

enum TxnState {
    Idle,
    /// After BEGIN, before the first statement that touches data. The snapshot
    /// is taken by that statement, as in PostgreSQL: a transaction that starts
    /// with a write has read nothing and cannot conflict with anyone.
    Begun,
    InRead(ReadTxn),
    InWrite(WriteTxn),
    /// Optimistic: wrote on a snapshot without the writer slot; see
    /// `WriteTxn::commit_optimistic`.
    InSpec(WriteTxn),
    Failed,
}

/// A statement of an optimistic transaction, as the client saw it run.
struct Logged {
    stmt: Statement,
    params: Vec<Value>,
    settings: Settings,
    digest: (u64, u64),
}

/// 128 bits over the columns, rows and tag a statement gave the client,
/// in order: two SipHash states, primed differently. Two runs that give
/// the client different answers collide with probability ~2^-128.
struct Digest([DefaultHasher; 2]);

impl Digest {
    fn new() -> Digest {
        let mut a = DefaultHasher::new();
        let mut b = DefaultHasher::new();
        0u8.hash(&mut a);
        1u8.hash(&mut b);
        Digest([a, b])
    }

    fn add<T: Hash + ?Sized>(&mut self, t: &T) {
        for h in &mut self.0 {
            t.hash(h);
        }
    }

    fn columns(&mut self, cols: &[ColumnInfo]) {
        self.add(&cols.len());
        for c in cols {
            self.add(&c.name);
            self.add(&c.ty);
        }
    }

    fn finish(&self) -> (u64, u64) {
        (self.0[0].finish(), self.0[1].finish())
    }
}

/// What a statement produced, besides rows sent to the sink.
#[derive(Debug, Clone, PartialEq, Hash)]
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
    /// `set_optimistic`: for transactions begun from now on.
    optimistic: bool,
    /// Whether the open transaction is optimistic (fixed at BEGIN).
    txn_optimistic: bool,
    /// Statements of the open optimistic transaction.
    log: Vec<Logged>,
    /// Pages the open optimistic transaction read before its first write.
    read_pages: RefCell<HashSet<PageId>>,
}

/// A read transaction that remembers which pages it read.
struct Recording<'a, T> {
    inner: &'a T,
    pages: &'a RefCell<HashSet<PageId>>,
}

impl<T: PageRead> PageRead for Recording<'_, T> {
    fn page(&self, id: PageId) -> Result<PageRef<'_>> {
        self.pages.borrow_mut().insert(id);
        self.inner.page(id)
    }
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
            optimistic: false,
            txn_optimistic: false,
            log: Vec::new(),
            read_pages: RefCell::new(HashSet::new()),
        }
    }

    /// Run explicit transactions begun from now on optimistically (see the
    /// module comment): writes no longer wait for the writer slot, and COMMIT
    /// may fail with 40001 when a concurrent commit changed what the
    /// transaction saw. Autocommit statements are unaffected.
    pub fn set_optimistic(&mut self, on: bool) {
        self.optimistic = on;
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
            TxnState::Begun | TxnState::InRead(_) | TxnState::InWrite(_) | TxnState::InSpec(_) => {
                b'T'
            }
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
        self.log.clear();
        self.read_pages.take();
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
                    TxnState::InWrite(w) | TxnState::InSpec(w) => {
                        checked_plan(w, id, settings, stmt)
                    }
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
                    TxnState::Idle => {
                        self.state = TxnState::Begun;
                        self.txn_optimistic = self.optimistic;
                        self.log.clear();
                        self.read_pages.take();
                    }
                    _ => {}
                }
                return Ok(Outcome::Command("BEGIN".into()));
            }
            Statement::Commit => {
                let state = std::mem::replace(&mut self.state, TxnState::Idle);
                let log = std::mem::take(&mut self.log);
                self.read_pages.take();
                return match state {
                    TxnState::InWrite(w) => w.commit().map(|_| Outcome::Command("COMMIT".into())),
                    TxnState::InSpec(w) => {
                        let (id, env) = (&self.identity, &mut self.env);
                        w.commit_optimistic(|latest| replay(latest, id, env, &log))
                            .map(|_| Outcome::Command("COMMIT".into()))
                    }
                    // COMMIT of a failed transaction rolls back, like PostgreSQL.
                    TxnState::Failed => Ok(Outcome::Command("ROLLBACK".into())),
                    _ => Ok(Outcome::Command("COMMIT".into())),
                };
            }
            Statement::Rollback => {
                let state = std::mem::replace(&mut self.state, TxnState::Idle);
                self.log.clear();
                self.read_pages.take();
                if let TxnState::InWrite(w) | TxnState::InSpec(w) = state {
                    w.rollback()?; // discards its pages
                }
                return Ok(Outcome::Command("ROLLBACK".into()));
            }
            _ => {}
        }
        if matches!(self.state, TxnState::Failed) {
            return Err(aborted());
        }
        let logged = self.txn_optimistic
            && !matches!(self.state, TxnState::Idle)
            && !matches!(
                stmt,
                Statement::Set { .. } | Statement::Show { .. } | Statement::Empty
            );
        let result = if logged {
            // Record what the client sees, for the replay at COMMIT.
            let settings = self.env.settings;
            let d = RefCell::new(Digest::new());
            let out = self.execute_inner(
                stmt,
                params,
                &mut |c| {
                    d.borrow_mut().columns(c);
                    on_columns(c)
                },
                &mut |r| {
                    d.borrow_mut().add(&r);
                    sink(r)
                },
            );
            if let Ok(o) = &out {
                d.borrow_mut().add(o);
                self.log.push(Logged {
                    stmt: stmt.clone(),
                    params: params.to_vec(),
                    settings,
                    digest: d.borrow().finish(),
                });
            }
            out
        } else {
            self.execute_inner(stmt, params, on_columns, sink)
        };
        if result.is_err() && !matches!(self.state, TxnState::Idle) {
            // Any error inside an explicit transaction aborts it; the writer
            // slot and private pages are released right away.
            let state = std::mem::replace(&mut self.state, TxnState::Failed);
            self.log.clear();
            self.read_pages.take();
            if let TxnState::InWrite(w) | TxnState::InSpec(w) = state {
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
                } else if name == "loopdb_optimistic" {
                    // loopdb only: how optimistic commits went (loopdb 26).
                    let st = self.db.stats();
                    limit = format!(
                        "unchanged={} validated={} replayed={} conflicts={} expiries={}",
                        st.optimistic_unchanged,
                        st.optimistic_validated,
                        st.optimistic_replayed,
                        st.optimistic_conflicts,
                        st.speculative_expiries
                    );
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
            if self.txn_optimistic {
                match &self.state {
                    TxnState::Begun => {
                        self.state = TxnState::InSpec(self.db.begin_speculative(None)?);
                    }
                    // Continue on the snapshot its reads saw: they are in the
                    // log, and replayed too.
                    TxnState::InRead(r) => {
                        let w = self.db.begin_speculative(Some(r.snapshot()))?;
                        w.note_reads(self.read_pages.take());
                        self.state = TxnState::InSpec(w);
                    }
                    _ => {}
                }
            }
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
                TxnState::InWrite(w) | TxnState::InSpec(w) => {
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
                TxnState::InRead(r) if self.txn_optimistic => {
                    // It may become a write transaction, validated against
                    // the pages it read (`WriteTxn::note_reads`).
                    let r = Recording {
                        inner: r,
                        pages: &self.read_pages,
                    };
                    run_read_stmt(&r, id, settings, stmt, params, on_columns, sink)
                }
                TxnState::InRead(r) => {
                    run_read_stmt(r, id, settings, stmt, params, on_columns, sink)
                }
                TxnState::InWrite(w) | TxnState::InSpec(w) => {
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

/// Run an optimistic transaction's statements again on `w` (the latest
/// state, under the writer slot): whether each gives the client the result
/// it already saw. An error that depends on the data (a duplicate key now,
/// a denied privilege) is a different result; I/O and the like are errors.
fn replay(w: &mut WriteTxn, id: &Identity, env: &mut PlanEnv, log: &[Logged]) -> Result<bool> {
    let saved = env.settings;
    let mut same = true;
    let mut failure = None;
    for e in log {
        env.settings = e.settings;
        let d = RefCell::new(Digest::new());
        let on_columns = &mut |c: &[ColumnInfo]| {
            d.borrow_mut().columns(c);
            Ok(())
        };
        let sink = &mut |r: Vec<Value>| {
            d.borrow_mut().add(&r);
            Ok(())
        };
        let out = if is_write(&e.stmt) {
            run_write_stmt(w, id, env, &e.stmt, &e.params, on_columns, sink)
        } else {
            run_read_stmt(&*w, id, env, &e.stmt, &e.params, on_columns, sink)
        };
        match out {
            Ok(o) => d.borrow_mut().add(&o),
            Err(Error::Sql { .. } | Error::TooLarge { .. }) => {
                same = false;
                break;
            }
            Err(err) => {
                failure = Some(err);
                break;
            }
        }
        if d.borrow().finish() != e.digest {
            same = false;
            break;
        }
    }
    env.settings = saved;
    match failure {
        Some(err) => Err(err),
        None => Ok(same),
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
