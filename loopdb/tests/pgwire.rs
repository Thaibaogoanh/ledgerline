//! Wire-protocol tests with a hand-written client: byte-level checks that a
//! real driver would hide (message order, error recovery, malformed input).

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use common::TempDir;
use loopdb::pgwire::Server;
use loopdb::{Database, Options};

fn start(dir: &TempDir, max_conn: usize) -> u16 {
    start_with(dir, max_conn, Duration::from_secs(30))
}

fn start_with(dir: &TempDir, max_conn: usize, idle: Duration) -> u16 {
    let db = Database::open(dir.path().join("w.db"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        Server::new(db, max_conn)
            .idle_in_transaction_timeout(idle)
            .serve(listener)
    });
    port
}

struct Client {
    s: TcpStream,
}

#[derive(Debug)]
struct Msg {
    tag: u8,
    body: Vec<u8>,
}

impl Msg {
    fn error_code(&self) -> String {
        assert_eq!(
            self.tag, b'E',
            "expected ErrorResponse, got {:?}",
            self.tag as char
        );
        let mut fields = self.body.split(|&b| b == 0);
        loop {
            let f = fields.next().unwrap();
            if f.first() == Some(&b'C') {
                return String::from_utf8(f[1..].to_vec()).unwrap();
            }
        }
    }

    fn data_row(&self) -> Vec<Option<String>> {
        assert_eq!(self.tag, b'D');
        let n = i16::from_be_bytes([self.body[0], self.body[1]]) as usize;
        let mut pos = 2;
        let mut out = Vec::new();
        for _ in 0..n {
            let len = i32::from_be_bytes(self.body[pos..pos + 4].try_into().unwrap());
            pos += 4;
            if len < 0 {
                out.push(None);
            } else {
                out.push(Some(
                    String::from_utf8_lossy(&self.body[pos..pos + len as usize]).into_owned(),
                ));
                pos += len as usize;
            }
        }
        out
    }
}

fn cstr(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}

impl Client {
    fn connect(port: u16, ssl_first: bool) -> (Client, Vec<Msg>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        if ssl_first {
            s.write_all(&8i32.to_be_bytes()).unwrap();
            s.write_all(&80877103i32.to_be_bytes()).unwrap();
            let mut answer = [0u8; 1];
            s.read_exact(&mut answer).unwrap();
            assert_eq!(&answer, b"N", "server must refuse TLS with 'N'");
        }
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes());
        cstr(&mut body, "user");
        cstr(&mut body, "test");
        body.push(0);
        s.write_all(&((body.len() + 4) as i32).to_be_bytes())
            .unwrap();
        s.write_all(&body).unwrap();
        let mut c = Client { s };
        // A refused connection gets one ErrorResponse and is closed.
        let mut msgs = Vec::new();
        loop {
            let m = c.recv();
            let done = matches!(m.tag, b'Z' | b'E');
            msgs.push(m);
            if done {
                return (c, msgs);
            }
        }
    }

    fn send(&mut self, tag: u8, body: &[u8]) {
        let mut m = vec![tag];
        m.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        m.extend_from_slice(body);
        self.s.write_all(&m).unwrap();
    }

    fn recv(&mut self) -> Msg {
        let mut h = [0u8; 5];
        self.s.read_exact(&mut h).unwrap();
        let len = i32::from_be_bytes(h[1..5].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        self.s.read_exact(&mut body).unwrap();
        Msg { tag: h[0], body }
    }

    fn until_ready(&mut self) -> Vec<Msg> {
        let mut v = Vec::new();
        loop {
            let m = self.recv();
            let done = m.tag == b'Z';
            v.push(m);
            if done {
                return v;
            }
        }
    }

    fn query(&mut self, sql: &str) -> Vec<Msg> {
        let mut b = Vec::new();
        cstr(&mut b, sql);
        self.send(b'Q', &b);
        self.until_ready()
    }

    fn parse(&mut self, name: &str, sql: &str, oids: &[i32]) {
        let mut b = Vec::new();
        cstr(&mut b, name);
        cstr(&mut b, sql);
        b.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for o in oids {
            b.extend_from_slice(&o.to_be_bytes());
        }
        self.send(b'P', &b);
    }

    fn bind_text(&mut self, stmt: &str, params: &[Option<&str>]) {
        let mut b = Vec::new();
        cstr(&mut b, "");
        cstr(&mut b, stmt);
        b.extend_from_slice(&0i16.to_be_bytes());
        b.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            match p {
                None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    b.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    b.extend_from_slice(s.as_bytes());
                }
            }
        }
        b.extend_from_slice(&0i16.to_be_bytes());
        self.send(b'B', &b);
    }

    fn describe_portal(&mut self) {
        self.send(b'D', b"P\0");
    }

    fn execute(&mut self) {
        let mut b = Vec::new();
        cstr(&mut b, "");
        b.extend_from_slice(&0i32.to_be_bytes());
        self.send(b'E', &b);
    }

    fn sync(&mut self) -> Vec<Msg> {
        self.send(b'S', &[]);
        self.until_ready()
    }
}

fn tags(msgs: &[Msg]) -> String {
    msgs.iter().map(|m| m.tag as char).collect()
}

#[test]
fn startup_and_simple_query() {
    let dir = TempDir::new("wire-simple");
    let port = start(&dir, 8);
    let (mut c, hello) = Client::connect(port, true);
    // AuthenticationOk, ParameterStatus×8, BackendKeyData, ReadyForQuery(idle).
    assert_eq!(tags(&hello), "RSSSSSSSSKZ");
    assert_eq!(hello.last().unwrap().body, b"I");

    let r = c.query("CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, NULL); SELECT * FROM t ORDER BY id");
    // CommandComplete ×2, RowDescription, DataRow ×2, CommandComplete, ReadyForQuery.
    assert_eq!(tags(&r), "CCTDDCZ");
    assert_eq!(r[3].data_row(), vec![Some("1".into()), Some("a".into())]);
    assert_eq!(r[4].data_row(), vec![Some("2".into()), None]);
    assert_eq!(r[5].body, b"SELECT 2\0");

    // Empty query → EmptyQueryResponse.
    assert_eq!(tags(&c.query("")), "IZ");
    // An error stops the rest of the string; status goes back to idle.
    let r = c.query("SELECT 1; SELECT nope FROM t; SELECT 3");
    assert_eq!(tags(&r), "TDCEZ");
    assert_eq!(r[3].error_code(), "42703");
    // Inside a transaction the status byte follows the session.
    assert_eq!(c.query("BEGIN").last().unwrap().body, b"T");
    assert_eq!(c.query("SELECT 1/0").last().unwrap().body, b"E");
    assert_eq!(c.query("ROLLBACK").last().unwrap().body, b"I");
}

#[test]
fn extended_protocol_and_error_recovery() {
    let dir = TempDir::new("wire-ext");
    let port = start(&dir, 8);
    let (mut c, _) = Client::connect(port, false);
    c.query("CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)");

    // Parse with an unspecified type: the server infers bigint from `id = $1`.
    c.parse("ins", "INSERT INTO t VALUES ($1, $2)", &[]);
    c.send(b'D', b"Sins\0");
    for (id, name) in [("1", Some("x")), ("2", None)] {
        c.bind_text("ins", &[Some(id), name]);
        c.execute();
    }
    let r = c.sync();
    // ParseComplete, ParameterDescription, NoData, (Bind, CommandComplete)×2, Ready.
    assert_eq!(tags(&r), "1tn2C2CZ");
    let pd = &r[1].body;
    assert_eq!(&pd[0..2], &2i16.to_be_bytes());
    assert_eq!(&pd[2..6], &20i32.to_be_bytes()); // int8
    assert_eq!(&pd[6..10], &25i32.to_be_bytes()); // text

    c.parse("", "SELECT name FROM t WHERE id = $1", &[23]); // client says int4
    c.bind_text("", &[Some("1")]);
    c.describe_portal();
    c.execute();
    let r = c.sync();
    assert_eq!(tags(&r), "12TDCZ");
    assert_eq!(r[3].data_row(), vec![Some("x".into())]);

    // An error in the middle of a pipeline: the server skips everything
    // until Sync, then answers ReadyForQuery once.
    c.parse("", "SELECT * FROM missing", &[]);
    c.bind_text("", &[]);
    c.execute();
    let r = c.sync();
    assert_eq!(tags(&r), "EZ");
    assert_eq!(r[0].error_code(), "42P01");
    // Bad parameter text → 22P02 at Bind.
    c.parse("", "SELECT $1 + 1", &[]);
    c.bind_text("", &[Some("abc")]);
    c.execute();
    let r = c.sync();
    assert_eq!(tags(&r), "1EZ");
    assert_eq!(r[1].error_code(), "22P02");
    // The connection is still healthy.
    assert_eq!(tags(&c.query("SELECT 1")), "TDCZ");
}

#[test]
fn hostile_input_is_rejected_not_allocated() {
    let dir = TempDir::new("wire-hostile");
    let port = start(&dir, 8);
    let (mut c, _) = Client::connect(port, false);
    // A header announcing a 2 GiB message must not make the server allocate it.
    c.s.write_all(&[b'Q']).unwrap();
    c.s.write_all(&i32::MAX.to_be_bytes()).unwrap();
    let m = c.recv();
    assert_eq!(m.error_code(), "08P01");
    // The server closes the connection afterwards.
    let mut buf = [0u8; 1];
    assert_eq!(c.s.read(&mut buf).unwrap_or(0), 0);

    // Unknown message type → protocol error, connection survives to Sync.
    let (mut c, _) = Client::connect(port, false);
    c.send(b'!', b"");
    let r = c.sync();
    assert_eq!(r[0].error_code(), "08P01");
}

#[test]
fn connection_limit() {
    let dir = TempDir::new("wire-limit");
    let port = start(&dir, 1);
    let (_first, _) = Client::connect(port, false);
    let (_second, msgs) = Client::connect(port, false);
    assert_eq!(msgs[0].error_code(), "53300");
}

#[test]
fn idle_writer_is_disconnected_and_releases_the_lock() {
    let dir = TempDir::new("wire-idle");
    let port = start_with(&dir, 8, Duration::from_millis(300));
    let (mut a, _) = Client::connect(port, false);
    a.query("CREATE TABLE t (id BIGINT PRIMARY KEY)");
    // `a` takes the writer slot and goes silent.
    assert_eq!(tags(&a.query("BEGIN; INSERT INTO t VALUES (1)")), "CCZ");

    // `b` wants to write: it waits until the server drops `a`, then succeeds.
    let (mut b, _) = Client::connect(port, false);
    let started = Instant::now();
    assert_eq!(tags(&b.query("INSERT INTO t VALUES (2)")), "CZ");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "b waited {:?}",
        started.elapsed()
    );

    // `a` got FATAL 25P03 and its uncommitted row is gone.
    assert_eq!(a.recv().error_code(), "25P03");
    let r = b.query("SELECT id FROM t ORDER BY id");
    assert_eq!(tags(&r), "TDCZ");
    assert_eq!(r[1].data_row(), vec![Some("2".into())]);
}

/// A connection thread panics while holding the database's locks. The
/// server must stop accepting (so a supervisor restarts it and recovery
/// runs) instead of staying up with every query panicking.
/// See docs/loopdb/14-panic-safety.md.
#[test]
fn server_stops_when_the_database_breaks() {
    use loopdb::fileio::trace;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let dir = TempDir::new("pgwire-broken");
    let opts = Options {
        checkpoint_after_frames: 1, // every commit checkpoints
        ..Options::default()
    };
    let db = Database::open(dir.path().join("w.db"), opts).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || done_tx.send(Server::new(db, 8).serve(listener)));
    let (mut victim, _) = Client::connect(port, false);
    let (mut other, _) = Client::connect(port, false);

    // Panic in the checkpoint's WAL reset: state, wal and wal_gen are held.
    let main_synced = Arc::new(AtomicBool::new(false));
    trace::set_sync_hook(
        dir.path(),
        Arc::new(move |path| {
            if !path.to_string_lossy().ends_with("-wal") {
                main_synced.store(true, Ordering::SeqCst);
            } else if main_synced.load(Ordering::SeqCst) {
                panic!("injected panic in the WAL reset");
            }
            Ok(())
        }),
    );
    let mut q = Vec::new();
    cstr(&mut q, "CREATE TABLE t (a BIGINT)");
    victim.send(b'Q', &q);
    let mut byte = [0u8; 1];
    let closed = matches!(victim.s.read(&mut byte), Ok(0) | Err(_));
    trace::clear_sync_hook(dir.path());
    assert!(closed, "the panicking connection should be closed");

    let served = done
        .recv_timeout(Duration::from_secs(20))
        .expect("server kept accepting on a broken database");
    let e = served.unwrap_err().to_string();
    assert!(e.contains("must be restarted"), "{e}");
    // A connection that was already open gets an error, not a panic.
    let r = other.query("SELECT 1");
    assert_eq!(r[0].error_code(), "57P02");
}

/// Simple-query messages back to back, as one write(2) of a pipelining client.
fn pipeline(sqls: &[&str]) -> Vec<u8> {
    let mut w = Vec::new();
    for sql in sqls {
        let mut b = Vec::new();
        cstr(&mut b, sql);
        w.push(b'Q');
        w.extend_from_slice(&((b.len() + 4) as i32).to_be_bytes());
        w.extend_from_slice(&b);
    }
    w
}

#[test]
fn pipelined_queries_are_answered_in_order() {
    let dir = TempDir::new("wire-pipeline");
    let port = start(&dir, 8);
    let (mut c, _) = Client::connect(port, false);
    c.query("CREATE TABLE t (id BIGINT PRIMARY KEY)");
    c.s.write_all(&pipeline(&[
        "BEGIN",
        "INSERT INTO t VALUES (1)",
        "COMMIT",
        "BEGIN",
        "INSERT INTO t VALUES (1)", // duplicate: the transaction fails
        "COMMIT",
        "SELECT count(*) FROM t",
    ]))
    .unwrap();
    let mut replies: Vec<Vec<Msg>> = (0..7).map(|_| c.until_ready()).collect();
    let status: Vec<u8> = replies.iter().map(|r| r.last().unwrap().body[0]).collect();
    assert_eq!(status, b"TTITEII");
    assert_eq!(tags(&replies[4]), "EZ");
    assert_eq!(replies[4][0].error_code(), "23505");
    let count = replies.pop().unwrap();
    assert_eq!(tags(&count), "TDCZ");
    assert_eq!(count[1].data_row(), vec![Some("1".into())]);
}

#[test]
fn terminate_after_a_pipeline_still_sends_every_reply() {
    let dir = TempDir::new("wire-pipeline-x");
    let port = start(&dir, 8);
    let (mut c, _) = Client::connect(port, false);
    let mut w = pipeline(&["SELECT 1", "SELECT 2"]);
    w.extend_from_slice(&[b'X', 0, 0, 0, 4]);
    c.s.write_all(&w).unwrap();
    // ready() held both replies back (the next message was buffered); the
    // Terminate must flush them before the connection closes.
    let mut all = Vec::new();
    c.s.read_to_end(&mut all).unwrap();
    let mut msgs = Vec::new();
    let mut rest = &all[..];
    while !rest.is_empty() {
        let len = i32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        msgs.push(Msg {
            tag: rest[0],
            body: rest[5..1 + len].to_vec(),
        });
        rest = &rest[1 + len..];
    }
    assert_eq!(tags(&msgs), "TDCZTDCZ");
    assert_eq!(msgs[5].data_row(), vec![Some("2".into())]);
}

#[test]
fn a_reply_is_not_held_for_a_half_sent_message() {
    let dir = TempDir::new("wire-pipeline-half");
    let port = start(&dir, 8);
    let (mut c, _) = Client::connect(port, false);
    let mut w = pipeline(&["SELECT 1"]);
    let next = pipeline(&["SELECT 2"]);
    w.extend_from_slice(&next[..3]); // the next message, cut inside its length
    c.s.write_all(&w).unwrap();
    // Holding the first reply until the second message completes would
    // deadlock a client that sends the rest only after the reply.
    c.s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(tags(&c.until_ready()), "TDCZ");
    c.s.write_all(&next[3..]).unwrap();
    let r = c.until_ready();
    assert_eq!(r[1].data_row(), vec![Some("2".into())]);
}

#[test]
fn optimistic_server_lets_open_transactions_write_side_by_side() {
    let dir = TempDir::new("wire-optimistic");
    let db = Database::open(dir.path().join("w.db"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        Server::new(db, 8)
            .optimistic_transactions(true)
            .serve(listener)
    });
    let (mut a, _) = Client::connect(port, false);
    let (mut b, _) = Client::connect(port, false);
    a.query("CREATE TABLE t (id BIGINT PRIMARY KEY)");
    a.query("BEGIN");
    assert_eq!(tags(&a.query("INSERT INTO t VALUES (1)")), "CZ");
    // With the single writer this would wait for a's COMMIT (5 s, then
    // an error); here it answers at once.
    b.s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    b.query("BEGIN");
    assert_eq!(tags(&b.query("INSERT INTO t VALUES (2)")), "CZ");
    assert_eq!(tags(&b.query("COMMIT")), "CZ");
    assert_eq!(tags(&a.query("COMMIT")), "CZ"); // replayed on top of b
    let r = a.query("SELECT count(*) FROM t");
    assert_eq!(r[1].data_row(), vec![Some("2".into())]);
    // The same key from two transactions: the second COMMIT is refused.
    a.query("BEGIN");
    b.query("BEGIN");
    a.query("INSERT INTO t VALUES (3)");
    b.query("INSERT INTO t VALUES (3)");
    assert_eq!(tags(&a.query("COMMIT")), "CZ");
    let r = b.query("COMMIT");
    assert_eq!(tags(&r), "EZ");
    assert_eq!(r[0].error_code(), "40001");
    assert_eq!(r[1].body, b"I");
}
