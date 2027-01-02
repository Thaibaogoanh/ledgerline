//! PostgreSQL frontend/backend protocol v3, server side.
//!
//! One OS thread per connection (see docs/loopdb/08-pg-wire-protocol.md §5
//! for why, and for the epoll alternative). Every message after startup is
//!
//! ```text
//! ┌──────┬──────────────────┬───────────────────────┐
//! │ type │ int32 length     │ body (length - 4)     │
//! │ 1 B  │ (includes itself)│                       │
//! └──────┴──────────────────┴───────────────────────┘
//! ```
//!
//! Supported: startup (SSL/GSS refused with 'N'), trust or
//! SCRAM-SHA-256 authentication, simple query, extended query (Parse/Bind/Describe/Execute/Close/Sync/
//! Flush), text and binary formats for bigint/boolean/text, ErrorResponse
//! with SQLSTATE, transaction status in ReadyForQuery.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::{self, Exchange, Failure, Users};
use crate::db::Database;
use crate::error::{Error, BROKEN};
use crate::sql::ast::Statement;
use crate::sql::session::{Outcome, Session, SERVER_VERSION};
use crate::sql::value::parse_bool;
use crate::sql::{ColumnInfo, DataType, Identity, Value};

/// Largest message we accept. A length field is attacker-controlled; without
/// a cap, one bogus header makes us allocate gigabytes.
const MAX_MESSAGE: usize = 64 << 20;

/// The same cap before login, when the sender is nobody yet.
const MAX_AUTH_MESSAGE: usize = 8 << 10;

const SSL_REQUEST: i32 = 80877103;
const GSSENC_REQUEST: i32 = 80877104;
const CANCEL_REQUEST: i32 = 80877102;
const PROTOCOL_3: i32 = 196608;

/// Default for `Server::idle_in_transaction_timeout`.
pub const DEFAULT_IDLE_IN_TRANSACTION: Duration = Duration::from_secs(30);

/// Default for `Server::login_timeout`.
pub const DEFAULT_LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Server {
    db: Database,
    max_connections: usize,
    idle_in_transaction: Duration,
    login_timeout: Duration,
    users: Option<Arc<Users>>,
    optimistic: bool,
    active: Arc<AtomicUsize>,
    next_pid: AtomicU32,
}

impl Server {
    pub fn new(db: Database, max_connections: usize) -> Server {
        Server {
            db,
            max_connections,
            idle_in_transaction: DEFAULT_IDLE_IN_TRANSACTION,
            login_timeout: DEFAULT_LOGIN_TIMEOUT,
            users: None,
            optimistic: false,
            active: Arc::new(AtomicUsize::new(0)),
            next_pid: AtomicU32::new(1),
        }
    }

    /// A session that holds the single writer slot and sends nothing for
    /// this long is disconnected (its transaction rolls back), so one stuck
    /// client cannot block every other writer. PostgreSQL's equivalent is
    /// `idle_in_transaction_session_timeout`.
    pub fn idle_in_transaction_timeout(mut self, d: Duration) -> Server {
        self.idle_in_transaction = d;
        self
    }

    /// Require SCRAM-SHA-256 logins. Without this, anyone who can connect is
    /// accepted ("trust").
    pub fn users(mut self, users: Users) -> Server {
        self.users = Some(Arc::new(users));
        self
    }

    /// Run explicit transactions optimistically (`Session::set_optimistic`):
    /// a transaction holds the writer slot only while its COMMIT validates
    /// it, not from its first write, so a client that waits for each reply
    /// no longer holds every other writer up across its round trips. COMMIT
    /// can then fail with 40001, which the client retries.
    pub fn optimistic_transactions(mut self, on: bool) -> Server {
        self.optimistic = on;
        self
    }

    /// Total time a connection may take to finish startup and login. It holds
    /// a connection slot meanwhile, so strangers must not be able to linger.
    pub fn login_timeout(mut self, d: Duration) -> Server {
        self.login_timeout = d;
        self
    }

    /// Accept connections, one thread each, until the database breaks (a
    /// thread panicked while changing shared state). Then this returns an
    /// error, and the process should exit: whoever restarts it gets a
    /// database rebuilt from its files, as after `kill -9`.
    pub fn serve(&self, listener: TcpListener) -> io::Result<()> {
        let wake = wake_address(listener.local_addr()?);
        for stream in listener.incoming() {
            if self.db.is_broken() {
                return Err(io::Error::other(BROKEN));
            }
            let stream = match stream {
                Ok(s) => s,
                // EMFILE/ENFILE (out of file descriptors) or a connection
                // reset before accept: keep serving the others.
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    continue;
                }
            };
            let db = self.db.clone();
            let active = self.active.clone();
            let over = active.fetch_add(1, Ordering::SeqCst) >= self.max_connections;
            let pid = self.next_pid.fetch_add(1, Ordering::Relaxed);
            let idle = (self.idle_in_transaction, self.optimistic);
            let login = (self.users.clone(), self.login_timeout);
            std::thread::Builder::new()
                .name(format!("conn-{pid}"))
                .spawn(move || {
                    // Released in Drop, so also when the thread unwinds from a
                    // panic: a bug in one connection must not leak its slot
                    // until the server refuses everyone ("too many clients").
                    let _slot = SlotGuard(active);
                    let peer = stream.peer_addr().ok();
                    let shared = db.clone();
                    // A panic ends this connection only. The default hook has
                    // already printed it; whether the others can go on depends
                    // on where it happened (Database::is_broken).
                    let run = catch_unwind(AssertUnwindSafe(|| {
                        Connection::run(db, stream, pid, over, idle, login)
                    }));
                    match run {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {}
                        Ok(Err(e)) => eprintln!("connection {pid} ({peer:?}): {e}"),
                        Err(_) => eprintln!("connection {pid} ({peer:?}) panicked and was closed"),
                    }
                    if shared.is_broken() {
                        // `accept` only looks at the flag when a connection
                        // arrives: be that connection.
                        let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
                    }
                })?;
        }
        Ok(())
    }
}

/// Where to connect to reach our own listener (a wildcard address is not
/// something one can connect to on every OS).
fn wake_address(listening: SocketAddr) -> SocketAddr {
    let ip = match listening.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, listening.port())
}

struct SlotGuard(Arc<AtomicUsize>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Prepared {
    stmt: Statement,
    param_types: Vec<DataType>,
    /// OIDs reported in ParameterDescription: what the client declared in
    /// Parse, else our inferred type. Drivers check that these match.
    param_oids: Vec<u32>,
}

/// The `user` parameter of a StartupMessage body; "loopdb" if there is none
/// and no authentication asks for one.
fn startup_user(params: &[u8]) -> String {
    let mut fields = params.split(|&b| b == 0);
    while let (Some(key), Some(value)) = (fields.next(), fields.next()) {
        if key.is_empty() {
            break;
        }
        if key == b"user" {
            return String::from_utf8_lossy(value).into_owned();
        }
    }
    String::new()
}

struct Portal {
    stmt: Statement,
    params: Vec<Value>,
    result_formats: Vec<i16>,
}

struct Connection {
    rd: BufReader<TcpStream>,
    wr: BufWriter<TcpStream>,
    session: Session,
    statements: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
    /// After an error in the extended protocol, skip messages until Sync.
    skip_until_sync: bool,
    idle_in_transaction: Duration,
    /// Whether the socket currently has a read timeout set.
    timeout_armed: bool,
}

impl Connection {
    fn run(
        db: Database,
        stream: TcpStream,
        pid: u32,
        over_limit: bool,
        (idle_in_transaction, optimistic): (Duration, bool),
        (users, login_timeout): (Option<Arc<Users>>, Duration),
    ) -> io::Result<()> {
        // Small request/response messages: disable Nagle so a reply is not
        // held back waiting for the client's delayed ACK (the 40 ms stall).
        stream.set_nodelay(true)?;
        let mut c = Connection {
            rd: BufReader::with_capacity(64 << 10, stream.try_clone()?),
            wr: BufWriter::with_capacity(64 << 10, stream),
            session: Session::new(db),
            statements: HashMap::new(),
            portals: HashMap::new(),
            skip_until_sync: false,
            idle_in_transaction,
            timeout_armed: false,
        };
        let deadline = Instant::now() + login_timeout;
        let Some(params) = c.startup(deadline)? else {
            return Ok(());
        };
        if over_limit {
            c.error(&Error::sql("53300", "sorry, too many clients already"))?;
            return c.wr.flush();
        }
        let user = startup_user(&params);
        let identity = match &users {
            Some(users) => {
                if let Err(e) = c.authenticate(users, &user, deadline) {
                    if let Error::Io(io) = e {
                        return Err(io);
                    }
                    c.fatal(&e)?;
                    return c.wr.flush();
                }
                Identity {
                    superuser: users.is_superuser(&user),
                    name: user,
                    accounts: Some(users.clone()),
                }
            }
            None if user.is_empty() => Identity::trusted("loopdb"),
            None => Identity::trusted(&user),
        };
        let superuser = if identity.superuser { "on" } else { "off" };
        c.session = Session::with_identity(c.session.database(), identity);
        c.session.set_optimistic(optimistic);
        c.rd.get_ref().set_read_timeout(None)?; // was set by read_before
        c.send(b'R', &0i32.to_be_bytes())?; // AuthenticationOk
        for (k, v) in [
            ("server_version", SERVER_VERSION),
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("TimeZone", "UTC"),
            ("integer_datetimes", "on"),
            ("standard_conforming_strings", "on"),
            ("is_superuser", superuser),
        ] {
            let mut b = Vec::new();
            cstr(&mut b, k);
            cstr(&mut b, v);
            c.send(b'S', &b)?;
        }
        let mut key = Vec::new();
        key.extend_from_slice(&(pid as i32).to_be_bytes());
        key.extend_from_slice(&(pid.wrapping_mul(2654435761) as i32).to_be_bytes());
        c.send(b'K', &key)?;
        c.ready()?;
        c.message_loop()
    }

    /// Handle SSLRequest/GSSENCRequest and the StartupMessage.
    /// Returns its parameters, or None if the client only wanted to cancel.
    fn startup(&mut self, deadline: Instant) -> io::Result<Option<Vec<u8>>> {
        loop {
            let mut len = [0; 4];
            self.read_before(deadline, &mut len)?;
            let len = i32::from_be_bytes(len) as usize;
            if !(8..=10_000).contains(&len) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bad startup length",
                ));
            }
            let mut body = vec![0; len - 4];
            self.read_before(deadline, &mut body)?;
            let code = i32::from_be_bytes(body[0..4].try_into().unwrap());
            match code {
                SSL_REQUEST | GSSENC_REQUEST => {
                    // "N": no TLS. The client may continue in plain text.
                    // TLS is terminated in front of us by loopdb-tls
                    // (docs/loopdb/15-tls.md).
                    self.wr.write_all(b"N")?;
                    self.wr.flush()?;
                }
                CANCEL_REQUEST => return Ok(None), // not supported; just close
                PROTOCOL_3 => return Ok(Some(body.split_off(4))),
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported protocol {}.{}", other >> 16, other & 0xFFFF),
                    ))
                }
            }
        }
    }

    /// `read_exact` that gives up at `deadline`, however slowly bytes trickle in.
    fn read_before(&mut self, deadline: Instant, mut buf: &mut [u8]) -> io::Result<()> {
        let late = || io::Error::new(io::ErrorKind::TimedOut, "login timed out");
        while !buf.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(late());
            }
            // Windows counts milliseconds, and 0 would mean "forever".
            let left = left.max(Duration::from_millis(1));
            self.rd.get_ref().set_read_timeout(Some(left))?;
            match self.rd.read(buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(late())
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// SASL exchange with SCRAM-SHA-256; Ok means the client knew the password.
    fn authenticate(&mut self, users: &Users, user: &str, deadline: Instant) -> Result<(), Error> {
        if user.is_empty() {
            return Err(Error::sql("28000", "no user name in startup packet"));
        }
        let refuse = |f: Failure| match f {
            Failure::Malformed(why) => {
                Error::sql("08P01", format!("malformed SCRAM message: {why}"))
            }
            Failure::Denied => Error::sql(
                "28P01",
                format!("password authentication failed for user \"{user}\""),
            ),
        };

        let mut offer = Vec::new();
        cstr(&mut offer, auth::MECHANISM);
        offer.push(0); // end of the mechanism list
        self.send_auth(10, &offer)?; // AuthenticationSASL

        let body = self.read_password_message(deadline)?;
        let mut m = Msg { b: &body, pos: 0 };
        if m.cstr()? != auth::MECHANISM {
            return Err(Error::sql("08P01", "unsupported SASL mechanism"));
        }
        let len = usize::try_from(m.i32()?)
            .map_err(|_| Error::sql("08P01", "missing SASL initial response"))?;
        let first = utf8(m.bytes(len)?)?;
        let (exchange, server_first) = Exchange::start(users, user, first).map_err(refuse)?;
        self.send_auth(11, server_first.as_bytes())?; // AuthenticationSASLContinue

        let body = self.read_password_message(deadline)?;
        let server_final = exchange.finish(utf8(&body)?).map_err(refuse)?;
        self.send_auth(12, server_final.as_bytes())?; // AuthenticationSASLFinal
        Ok(())
    }

    fn send_auth(&mut self, code: i32, data: &[u8]) -> io::Result<()> {
        let mut b = code.to_be_bytes().to_vec();
        b.extend_from_slice(data);
        self.send(b'R', &b)?;
        self.wr.flush()
    }

    fn read_password_message(&mut self, deadline: Instant) -> Result<Vec<u8>, Error> {
        let mut head = [0; 5];
        self.read_before(deadline, &mut head)?;
        let len = i32::from_be_bytes(head[1..].try_into().unwrap());
        if head[0] != b'p' || len < 4 || len as usize - 4 > MAX_AUTH_MESSAGE {
            return Err(Error::sql("08P01", "expected a SASL response"));
        }
        let mut body = vec![0; len as usize - 4];
        self.read_before(deadline, &mut body)?;
        Ok(body)
    }

    fn message_loop(&mut self) -> io::Result<()> {
        loop {
            // Arm a read timeout only while we hold the writer slot; a
            // blocked recv() then fails with EAGAIN (Linux) or WSAETIMEDOUT
            // (Windows) instead of sleeping forever.
            let want = self.session.holds_writer();
            if want != self.timeout_armed {
                let t = want.then_some(self.idle_in_transaction);
                self.rd.get_ref().set_read_timeout(t)?;
                self.timeout_armed = want;
            }
            let mut tag = [0u8; 1];
            match self.rd.read_exact(&mut tag) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    self.session.abort(); // releases the writer slot now
                    self.fatal(&Error::sql(
                        "25P03",
                        "terminating connection due to idle-in-transaction timeout",
                    ))?;
                    return self.wr.flush();
                }
                Err(e) => return Err(e),
            }
            let len = read_i32(&mut self.rd)?;
            if len < 4 || len as usize - 4 > MAX_MESSAGE {
                self.error(&Error::sql("08P01", "invalid message length"))?;
                return self.wr.flush();
            }
            let mut body = vec![0; len as usize - 4];
            self.rd.read_exact(&mut body)?;
            let mut m = Msg { b: &body, pos: 0 };

            if self.skip_until_sync && !matches!(tag[0], b'S' | b'X') {
                continue;
            }
            let result = match tag[0] {
                b'Q' => self.simple_query(&mut m),
                b'P' => self.parse(&mut m),
                b'B' => self.bind(&mut m),
                b'D' => self.describe(&mut m),
                b'E' => self.execute(&mut m),
                b'C' => self.close(&mut m),
                b'H' => {
                    self.wr.flush()?;
                    Ok(())
                }
                b'S' => {
                    self.skip_until_sync = false;
                    self.ready()?;
                    Ok(())
                }
                b'X' => return self.wr.flush(), // replies held back by ready()
                other => Err(Error::sql(
                    "08P01",
                    format!("unsupported message type '{}'", other as char),
                )),
            };
            if let Err(e) = result {
                if let Error::Io(io) = e {
                    return Err(io); // the socket itself failed
                }
                self.error(&e)?;
                if tag[0] == b'Q' {
                    self.ready()?;
                } else {
                    self.skip_until_sync = true;
                }
            }
        }
    }

    // ------------------------------------------------------------ simple query

    fn simple_query(&mut self, m: &mut Msg) -> Result<(), Error> {
        let sql = m.cstr()?;
        let stmts = crate::sql::parser::parse_sql(&sql);
        let stmts = match stmts {
            Ok(s) => s,
            Err(e) => {
                self.error(&e)?;
                return Ok(self.ready()?);
            }
        };
        for stmt in &stmts {
            if let Err(e) = self.run_statement(stmt, &[], None) {
                if let Error::Io(io) = e {
                    return Err(Error::Io(io));
                }
                self.error(&e)?;
                break;
            }
        }
        self.ready()?;
        Ok(())
    }

    /// Execute a statement, streaming DataRows. `formats` = None means the
    /// simple protocol: send RowDescription first, everything in text.
    fn run_statement(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        formats: Option<&[i16]>,
    ) -> Result<(), Error> {
        let simple = formats.is_none();
        let formats = formats.unwrap_or(&[]).to_vec();
        // Both callbacks write to the socket buffer and share the column
        // types, so they borrow them through RefCells.
        let types: RefCell<Vec<Option<DataType>>> = RefCell::new(Vec::new());
        let wr = RefCell::new(&mut self.wr);
        let outcome = self.session.execute(
            stmt,
            params,
            &mut |cols| {
                *types.borrow_mut() = cols.iter().map(|c| c.ty).collect();
                if simple && !cols.is_empty() {
                    send(&mut wr.borrow_mut(), b'T', &row_description(cols, &[]))?;
                }
                Ok(())
            },
            &mut |row| {
                let types = types.borrow();
                let mut b = Vec::with_capacity(64);
                b.extend_from_slice(&(row.len() as i16).to_be_bytes());
                for (i, v) in row.iter().enumerate() {
                    let binary = format_for(&formats, i) == 1;
                    match encode_value(v, types.get(i).copied().flatten(), binary) {
                        None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                        Some(bytes) => {
                            b.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                            b.extend_from_slice(&bytes);
                        }
                    }
                }
                send(&mut wr.borrow_mut(), b'D', &b)?;
                Ok(())
            },
        )?;
        match outcome {
            Outcome::Command(tag) => {
                let mut b = Vec::new();
                cstr(&mut b, &tag);
                self.send(b'C', &b)?;
            }
            Outcome::Empty => self.send(b'I', &[])?,
        }
        Ok(())
    }

    // --------------------------------------------------------- extended query

    fn parse(&mut self, m: &mut Msg) -> Result<(), Error> {
        let name = m.cstr()?;
        let sql = m.cstr()?;
        let n = m.count()?;
        let mut declared = Vec::with_capacity(n);
        for _ in 0..n {
            declared.push(m.i32()? as u32);
        }
        let stmt = Session::parse_one(&sql)?;
        let desc = self.session.describe(&stmt)?;
        let count = desc.params.len().max(declared.len());
        let mut param_types = Vec::with_capacity(count);
        let mut param_oids = Vec::with_capacity(count);
        for i in 0..count {
            let declared = declared
                .get(i)
                .copied()
                .filter(|&o| type_from_oid(o).is_some());
            let ty = match declared.and_then(type_from_oid) {
                Some(t) => t,
                None => desc
                    .params
                    .get(i)
                    .copied()
                    .flatten()
                    .unwrap_or(DataType::Text),
            };
            param_types.push(ty);
            param_oids.push(declared.unwrap_or(ty.pg_oid()));
        }
        self.statements.insert(
            name,
            Prepared {
                stmt,
                param_types,
                param_oids,
            },
        );
        self.send(b'1', &[])?; // ParseComplete
        Ok(())
    }

    fn bind(&mut self, m: &mut Msg) -> Result<(), Error> {
        let portal = m.cstr()?;
        let name = m.cstr()?;
        let prepared = self.statements.get(&name).ok_or_else(|| {
            Error::sql(
                "26000",
                format!("prepared statement \"{name}\" does not exist"),
            )
        })?;
        let nf = m.count()?;
        let mut pformats = Vec::with_capacity(nf);
        for _ in 0..nf {
            pformats.push(m.i16()?);
        }
        let np = m.count()?;
        if np != prepared.param_types.len() {
            return Err(Error::sql(
                "08P01",
                format!(
                    "bind message supplies {np} parameters, but prepared statement \"{name}\" requires {}",
                    prepared.param_types.len()
                ),
            ));
        }
        let mut params = Vec::with_capacity(np);
        for i in 0..np {
            let len = m.i32()?;
            if len < 0 {
                params.push(Value::Null);
                continue;
            }
            let raw = m.bytes(len as usize)?;
            params.push(decode_param(
                raw,
                prepared.param_types[i],
                format_for(&pformats, i) == 1,
            )?);
        }
        let nr = m.count()?;
        let mut result_formats = Vec::with_capacity(nr);
        for _ in 0..nr {
            result_formats.push(m.i16()?);
        }
        let stmt = prepared.stmt.clone();
        self.portals.insert(
            portal,
            Portal {
                stmt,
                params,
                result_formats,
            },
        );
        self.send(b'2', &[])?; // BindComplete
        Ok(())
    }

    fn describe(&mut self, m: &mut Msg) -> Result<(), Error> {
        let kind = m.u8()?;
        let name = m.cstr()?;
        match kind {
            b'S' => {
                let p = self.statements.get(&name).ok_or_else(|| {
                    Error::sql(
                        "26000",
                        format!("prepared statement \"{name}\" does not exist"),
                    )
                })?;
                let mut b = Vec::new();
                b.extend_from_slice(&(p.param_oids.len() as i16).to_be_bytes());
                for oid in &p.param_oids {
                    b.extend_from_slice(&(*oid as i32).to_be_bytes());
                }
                let stmt = p.stmt.clone();
                self.send(b't', &b)?; // ParameterDescription
                let d = self.session.describe(&stmt)?;
                self.send_columns(&d.columns, &[])?;
            }
            b'P' => {
                let p = self.portals.get(&name).ok_or_else(|| {
                    Error::sql("34000", format!("portal \"{name}\" does not exist"))
                })?;
                let (stmt, formats) = (p.stmt.clone(), p.result_formats.clone());
                let d = self.session.describe(&stmt)?;
                self.send_columns(&d.columns, &formats)?;
            }
            _ => return Err(Error::sql("08P01", "invalid DESCRIBE message subtype")),
        }
        Ok(())
    }

    fn send_columns(&mut self, cols: &[ColumnInfo], formats: &[i16]) -> io::Result<()> {
        if cols.is_empty() {
            self.send(b'n', &[]) // NoData
        } else {
            self.send(b'T', &row_description(cols, formats))
        }
    }

    fn execute(&mut self, m: &mut Msg) -> Result<(), Error> {
        let name = m.cstr()?;
        let _max_rows = m.i32()?; // 0 = all; row limits (PortalSuspended) not implemented
        let p = self
            .portals
            .get(&name)
            .ok_or_else(|| Error::sql("34000", format!("portal \"{name}\" does not exist")))?;
        let (stmt, params, formats) = (p.stmt.clone(), p.params.clone(), p.result_formats.clone());
        self.run_statement(&stmt, &params, Some(&formats))
    }

    fn close(&mut self, m: &mut Msg) -> Result<(), Error> {
        let kind = m.u8()?;
        let name = m.cstr()?;
        match kind {
            b'S' => {
                self.statements.remove(&name);
            }
            b'P' => {
                self.portals.remove(&name);
            }
            _ => return Err(Error::sql("08P01", "invalid CLOSE message subtype")),
        }
        self.send(b'3', &[])?; // CloseComplete
        Ok(())
    }

    // ------------------------------------------------------------------ output

    fn send(&mut self, tag: u8, body: &[u8]) -> io::Result<()> {
        send(&mut self.wr, tag, body)
    }

    fn ready(&mut self) -> io::Result<()> {
        let status = [self.session.status()];
        self.send(b'Z', &status)?;
        // The only place we flush in the normal flow: one write(2) per
        // round trip instead of one per message. A pipelining client has
        // already sent its next message: answer that first, and send both
        // replies in one write(2).
        if complete_message(self.rd.buffer()) {
            return Ok(());
        }
        self.wr.flush()
    }

    fn error(&mut self, e: &Error) -> io::Result<()> {
        self.report("ERROR", e)
    }

    fn fatal(&mut self, e: &Error) -> io::Result<()> {
        self.report("FATAL", e)
    }

    fn report(&mut self, severity: &str, e: &Error) -> io::Result<()> {
        let text = e.to_string();
        let (message, detail) = match text.split_once("\nDETAIL: ") {
            Some((m, d)) => (m.to_string(), Some(d.to_string())),
            None => (text, None),
        };
        let mut b = Vec::new();
        for (field, value) in [(b'S', severity), (b'V', severity), (b'C', e.sqlstate())] {
            b.push(field);
            cstr(&mut b, value);
        }
        b.push(b'M');
        cstr(&mut b, &message);
        if let Some(d) = detail {
            b.push(b'D');
            cstr(&mut b, &d);
        }
        b.push(0);
        self.send(b'E', &b)
    }
}

/// Whether `buf` starts with a whole message (tag, length, body). Only then
/// may a reply wait in the write buffer: the next read will not block, so
/// the reply cannot be stuck behind a client that waits for it.
fn complete_message(buf: &[u8]) -> bool {
    let Some(len) = buf.get(1..5) else {
        return false;
    };
    let len = i32::from_be_bytes(len.try_into().unwrap());
    len >= 4 && buf.len() > len as usize
}

fn utf8(b: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(b).map_err(|_| Error::sql("08P01", "invalid UTF-8 in SASL message"))
}

fn send(wr: &mut BufWriter<TcpStream>, tag: u8, body: &[u8]) -> io::Result<()> {
    wr.write_all(&[tag])?;
    wr.write_all(&((body.len() + 4) as i32).to_be_bytes())?;
    wr.write_all(body)
}

fn row_description(cols: &[ColumnInfo], formats: &[i16]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (i, c) in cols.iter().enumerate() {
        let ty = c.ty.unwrap_or(DataType::Text);
        cstr(&mut b, &c.name);
        b.extend_from_slice(&0i32.to_be_bytes()); // table OID
        b.extend_from_slice(&0i16.to_be_bytes()); // column number
        b.extend_from_slice(&(ty.pg_oid() as i32).to_be_bytes());
        b.extend_from_slice(&ty.pg_len().to_be_bytes());
        b.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
        b.extend_from_slice(&format_for(formats, i).to_be_bytes());
    }
    b
}

/// Format code for column/parameter `i`: none given = text, one = all.
fn format_for(formats: &[i16], i: usize) -> i16 {
    match formats.len() {
        0 => 0,
        1 => formats[0],
        _ => formats.get(i).copied().unwrap_or(0),
    }
}

fn type_from_oid(oid: u32) -> Option<DataType> {
    Some(match oid {
        20 | 21 | 23 => DataType::Int,      // int8, int2, int4
        25 | 1043 | 1042 => DataType::Text, // text, varchar, bpchar
        16 => DataType::Bool,
        _ => return None, // 0 = unspecified, others: use the inferred type
    })
}

fn decode_param(raw: &[u8], ty: DataType, binary: bool) -> Result<Value, Error> {
    let bad = |what: &str| Error::sql("22P02", format!("invalid {what} parameter"));
    if binary {
        return Ok(match ty {
            DataType::Int => match raw.len() {
                8 => Value::Int(i64::from_be_bytes(raw.try_into().unwrap())),
                4 => Value::Int(i32::from_be_bytes(raw.try_into().unwrap()) as i64),
                2 => Value::Int(i16::from_be_bytes(raw.try_into().unwrap()) as i64),
                _ => return Err(bad("binary integer")),
            },
            DataType::Bool => match raw {
                [b] => Value::Bool(*b != 0),
                _ => return Err(bad("binary boolean")),
            },
            DataType::Text => {
                Value::Text(String::from_utf8(raw.to_vec()).map_err(|_| bad("UTF-8 text"))?)
            }
        });
    }
    let s = std::str::from_utf8(raw).map_err(|_| bad("UTF-8 text"))?;
    match ty {
        DataType::Text => Ok(Value::Text(s.to_string())),
        DataType::Int => Value::Text(s.to_string()).coerce(DataType::Int),
        DataType::Bool => Ok(Value::Bool(parse_bool(s)?)),
    }
}

fn encode_value(v: &Value, ty: Option<DataType>, binary: bool) -> Option<Vec<u8>> {
    if !binary {
        return v.to_pg_text().map(String::into_bytes);
    }
    Some(match (v, ty) {
        (Value::Null, _) => return None,
        (Value::Int(i), _) => i.to_be_bytes().to_vec(),
        (Value::Bool(b), _) => vec![*b as u8],
        (Value::Text(s), _) => s.as_bytes().to_vec(),
    })
}

fn cstr(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}

fn read_i32(r: &mut impl Read) -> io::Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_be_bytes(b))
}

/// Cursor over a message body; every read is bounds-checked.
struct Msg<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Msg<'_> {
    fn bytes(&mut self, n: usize) -> Result<&[u8], Error> {
        let s = self
            .pos
            .checked_add(n)
            .and_then(|end| self.b.get(self.pos..end))
            .ok_or_else(|| Error::sql("08P01", "message too short"))?;
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }
    fn i16(&mut self) -> Result<i16, Error> {
        Ok(i16::from_be_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    /// An Int16 element count (parameters, formats). Negative is a protocol
    /// violation: cast to usize it would be ~1.8e19 and `Vec::with_capacity`
    /// would panic the connection thread (found by tests/fuzz.rs).
    fn count(&mut self) -> Result<usize, Error> {
        let n = self.i16()?;
        usize::try_from(n).map_err(|_| Error::sql("08P01", format!("invalid element count {n}")))
    }
    fn i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_be_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn cstr(&mut self) -> Result<String, Error> {
        let rest = &self.b[self.pos..];
        let end = rest
            .iter()
            .position(|&c| c == 0)
            .ok_or_else(|| Error::sql("08P01", "unterminated string in message"))?;
        let s = String::from_utf8(rest[..end].to_vec())
            .map_err(|_| Error::sql("22021", "invalid byte sequence for encoding \"UTF8\""))?;
        self.pos += end + 1;
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::complete_message;

    #[test]
    fn a_reply_waits_only_for_a_whole_buffered_message() {
        let q = |body: &[u8]| {
            let mut m = vec![b'Q'];
            m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
            m.extend_from_slice(body);
            m
        };
        let whole = q(b"COMMIT\0");
        assert!(complete_message(&whole));
        assert!(complete_message(&[whole.clone(), q(b"x")].concat()));
        assert!(complete_message(&[b'S', 0, 0, 0, 4])); // Sync: no body
        assert!(!complete_message(&[]));
        assert!(!complete_message(&whole[..4])); // length not all there
        assert!(!complete_message(&whole[..whole.len() - 1])); // body short
        assert!(!complete_message(&[b'Q', 0, 0, 0, 3])); // invalid length
        assert!(!complete_message(&[b'Q', 0xff, 0xff, 0xff, 0xff])); // negative
    }
}
