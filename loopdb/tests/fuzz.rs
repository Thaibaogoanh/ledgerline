//! Fuzzing without a fuzzing framework (loopdb has no dependencies, and
//! cargo-fuzz needs nightly + libFuzzer): seeded mutation of a corpus of
//! valid inputs, run inside `cargo test`, deterministic for a given seed.
//!
//! Property everywhere: hostile input yields an error, never a panic, a hang
//! or a crash. Why it matters here: the SQL parser and the wire protocol face
//! the network. A panicking connection thread leaks its connection slot, and
//! a panic while a mutex is held poisons it for every other connection; a
//! stack overflow aborts the whole server process.
//!
//! Iterations: LOOPDB_FUZZ_ITERS (default 30,000 for the parser).
//! Seed: LOOPDB_FUZZ_SEED (default 1). A failure prints the exact input.

mod common;

use common::{Rng, TempDir};
use loopdb::pgwire::Server;
use loopdb::sql::parser::{parse_sql, MAX_EXPR_DEPTH};
use loopdb::sql::{Identity, Session};
use loopdb::{Database, Options};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CORPUS: &[&str] = &[
    "SELECT 1",
    "SELECT 1 + 2 * 3, -7 / 2, -7 % 2, 'a' || 'b'",
    "SELECT * FROM accounts ORDER BY id DESC LIMIT 1 OFFSET 0",
    "SELECT * FROM entries WHERE account_id = 2 AND entry_id >= 2",
    "SELECT a.owner FROM accounts a LEFT JOIN entries e ON e.account_id = a.id WHERE e.account_id IS NULL",
    "SELECT account_id, count(*), sum(amount) FROM entries GROUP BY account_id HAVING count(*) > 1",
    "SELECT amount * 2 AS dbl, upper(memo) FROM entries WHERE account_id = 2 ORDER BY 1 LIMIT 2",
    "SELECT coalesce(NULL, 'x' || 1), NULL = NULL, NOT (NULL::boolean), 1 IN (2, NULL)",
    "SELECT 9223372036854775807 + 1",
    "INSERT INTO accounts VALUES (1, 'dup', false), (4, 'dan', false) ON CONFLICT DO NOTHING",
    "INSERT INTO entries VALUES ($1, $2, $3, $4)",
    "INSERT INTO accounts (id, owner) VALUES (9, 'it''s')",
    "UPDATE accounts SET frozen = true WHERE id = 1",
    "DELETE FROM accounts WHERE id > 100 RETURNING owner",
    "CREATE TABLE kv (k BIGINT PRIMARY KEY, grp BIGINT NOT NULL, v TEXT)",
    "CREATE TABLE IF NOT EXISTS log (x BIGINT, PRIMARY KEY (x))",
    "CREATE UNIQUE INDEX accounts_owner ON accounts (owner)",
    "DROP TABLE log",
    "EXPLAIN SELECT * FROM accounts a JOIN entries e ON e.account_id = a.id",
    "BEGIN; UPDATE accounts SET frozen = true WHERE id = 1; COMMIT",
    "ROLLBACK",
];

const TOKENS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "(",
    ")",
    ",",
    "*",
    "+",
    "-",
    "/",
    "%",
    "||",
    "=",
    "<>",
    "<=",
    ">=",
    "<",
    ">",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "JOIN",
    "LEFT",
    "ON",
    "GROUP",
    "BY",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "RETURNING",
    "CREATE",
    "TABLE",
    "INDEX",
    "UNIQUE",
    "PRIMARY",
    "KEY",
    "BIGINT",
    "TEXT",
    "BOOLEAN",
    "CONFLICT",
    "DO",
    "NOTHING",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "EXPLAIN",
    "DROP",
    "::",
    "$1",
    "$0",
    "$99999999999999999999",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "1e999",
    "0",
    "'x'",
    "''",
    "'it''s'",
    "'",
    "\"q\"",
    "\"",
    "accounts",
    "entries",
    "a",
    "e",
    "id",
    "amount",
    "count",
    "sum",
    "coalesce",
    "upper",
    "true",
    "false",
    ";",
    "AS",
    "DISTINCT",
    "--c\n",
    "/*",
    "*/",
    ".",
    "é",
    "日本",
    "\u{0}",
    "\u{FEFF}",
    "𝕏",
];

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One random edit of the input (bytes, so multi-byte characters get cut).
fn mutate(rng: &mut Rng, input: &str) -> String {
    let mut b = input.as_bytes().to_vec();
    for _ in 0..1 + rng.below(4) {
        let len = b.len() as u64;
        let at = if len == 0 {
            0
        } else {
            rng.below(len + 1) as usize
        };
        match rng.below(7) {
            0 if len > 0 => {
                let end = (at + 1 + rng.below(8) as usize).min(b.len());
                b.drain(at.min(b.len())..end);
            }
            1 => {
                let t = TOKENS[rng.below(TOKENS.len() as u64) as usize];
                let mut ins = format!(" {t} ").into_bytes();
                b.splice(at..at, ins.drain(..));
            }
            2 if len > 0 => {
                let start = rng.below(len) as usize;
                let end = (start + 1 + rng.below(16) as usize).min(b.len());
                let chunk = b[start..end].to_vec();
                b.splice(at..at, chunk);
            }
            3 => b.truncate(at),
            4 if len > 0 => {
                let i = rng.below(len) as usize;
                b[i] = rng.next_u64() as u8;
            }
            5 => {
                // repeat a nesting-prone fragment
                let frag = ["(", "-", "NOT ", "((1)", "'a'||"][rng.below(5) as usize];
                let n = 1 + rng.below(40) as usize;
                b.splice(at..at, frag.repeat(n).into_bytes());
            }
            _ => {}
        }
    }
    String::from_utf8_lossy(&b).into_owned()
}

fn random_tokens(rng: &mut Rng) -> String {
    (0..1 + rng.below(25))
        .map(|_| TOKENS[rng.below(TOKENS.len() as u64) as usize])
        .collect::<Vec<_>>()
        .join(" ")
}

fn quiet_panics() -> Arc<AtomicUsize> {
    // Count panics instead of printing thousands of backtraces; the test
    // reports the first failing input itself.
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    // Only server connection threads ("conn-N") count: the hook is global and
    // other tests in this binary run in parallel.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let conn = std::thread::current()
            .name()
            .is_some_and(|n| n.starts_with("conn-"));
        if conn {
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                eprintln!("connection thread panic: {info}");
            }
        } else {
            default_hook(info);
        }
    }));
    count
}

#[test]
fn parser_never_panics_on_mutated_sql() {
    let iters = env_u64("LOOPDB_FUZZ_ITERS", 30_000);
    let mut rng = Rng::new(env_u64("LOOPDB_FUZZ_SEED", 1));
    let mut failures = Vec::new();
    let (mut ok, mut err) = (0u64, 0u64);
    for i in 0..iters {
        let input = if i % 4 == 0 {
            random_tokens(&mut rng)
        } else {
            let base = CORPUS[rng.below(CORPUS.len() as u64) as usize];
            mutate(&mut rng, base)
        };
        match catch_unwind(|| parse_sql(&input)) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(_)) => err += 1,
            Err(_) => failures.push(input),
        }
        if failures.len() >= 5 {
            break;
        }
    }
    println!(
        "parser fuzz: {iters} inputs, {ok} parsed, {err} rejected, {} panics",
        failures.len()
    );
    assert!(failures.is_empty(), "parser panicked on: {failures:#?}");
}

#[test]
fn deeply_nested_input_is_rejected_not_a_stack_overflow() {
    // A stack overflow is not a panic: it aborts the process. Run on a thread
    // with the same 2 MiB stack a server connection thread gets.
    let cases: Vec<String> = vec![
        format!("SELECT {}1{}", "(".repeat(100_000), ")".repeat(100_000)),
        format!("SELECT {}1", "- ".repeat(100_000)), // "--" would start a comment
        format!("SELECT {}true", "NOT ".repeat(100_000)),
        format!("SELECT 1{}", " + 1".repeat(100_000)),
        format!("SELECT {}", "'a' || ".repeat(100_000) + "'a'"),
    ];
    for sql in cases {
        let head: String = sql.chars().take(24).collect();
        let r = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || parse_sql(&sql).map(|_| ()).map_err(|e| e.sqlstate()))
            .unwrap()
            .join()
            .unwrap_or_else(|_| panic!("{head}…: panicked"));
        assert_eq!(r, Err("54001"), "{head}…: must be rejected as too deep");
    }
}

#[test]
fn expressions_just_below_the_depth_limit_parse_and_execute() {
    // The limit is only safe if the deepest ACCEPTED expression can also be
    // planned, evaluated and dropped on a connection thread's 2 MiB stack.
    let n = MAX_EXPR_DEPTH - 2;
    let cases: Vec<(String, String)> = vec![
        (
            format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n)),
            "1".into(),
        ),
        (
            format!("SELECT {}1", "- ".repeat(n)),
            if n % 2 == 0 { "1" } else { "-1" }.into(),
        ),
        (
            format!("SELECT {}true", "NOT ".repeat(n)),
            if n % 2 == 1 { "FALSE" } else { "TRUE" }.into(),
        ),
        (format!("SELECT 0{}", " + 1".repeat(n)), n.to_string()),
        (
            format!(
                "SELECT coalesce({}1{})",
                "coalesce(".repeat(n - 1),
                ")".repeat(n - 1)
            ),
            "1".into(),
        ),
    ];
    for (sql, want) in cases {
        let head: String = sql.chars().take(24).collect();
        let got = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let dir = TempDir::new("fuzz-deep-ok");
                let db = Database::open(dir.path().join("d.db"), Options::default()).unwrap();
                let mut s = Session::new(db);
                let r = s.query(&sql).unwrap_or_else(|e| panic!("rejected: {e}"));
                r[0].rows[0][0].to_string()
            })
            .unwrap()
            .join()
            .unwrap_or_else(|_| panic!("{head}…: panicked"));
        assert_eq!(got, want, "{head}…");
    }
}

#[test]
fn sql_execution_never_panics_on_mutated_statements() {
    let iters = env_u64("LOOPDB_FUZZ_EXEC_ITERS", 3_000);
    let mut rng = Rng::new(env_u64("LOOPDB_FUZZ_SEED", 1) ^ 0xE7EC);
    let dir = TempDir::new("fuzz-exec");
    let db = Database::open(dir.path().join("f.db"), Options::default()).unwrap();
    let mut s = Session::new(db.clone());
    s.query(
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, frozen BOOLEAN);
         CREATE TABLE entries (account_id BIGINT, entry_id BIGINT, amount BIGINT NOT NULL, memo TEXT,
                               PRIMARY KEY (account_id, entry_id));
         INSERT INTO accounts VALUES (1, 'alice', false), (2, 'bob', false), (3, 'carol', true);
         INSERT INTO entries VALUES (1, 1, 100, 'deposit'), (1, 2, -30, 'buy'), (2, 1, 50, NULL);",
    )
    .unwrap();
    let mut failures = Vec::new();
    let (mut ok, mut err) = (0u64, 0u64);
    for _ in 0..iters {
        let base = CORPUS[rng.below(CORPUS.len() as u64) as usize];
        let input = mutate(&mut rng, base);
        match catch_unwind(AssertUnwindSafe(|| s.query(&input))) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(_)) => err += 1,
            Err(_) => {
                failures.push(input);
                s = Session::new(db.clone());
            }
        }
        if s.status() != b'I' {
            let _ = s.query("ROLLBACK");
        }
        if failures.len() >= 5 {
            break;
        }
    }
    println!(
        "execution fuzz: {iters} statements, {ok} ok, {err} errors, {} panics",
        failures.len()
    );
    assert!(failures.is_empty(), "execution panicked on: {failures:#?}");
    // The database is still usable afterwards (no poisoned lock).
    let mut fresh = Session::new(db);
    fresh.query("SELECT count(*) FROM accounts").unwrap();
}

// ---- wire protocol ---------------------------------------------------------

fn msg(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![kind];
    m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
    m.extend_from_slice(body);
    m
}

fn cstr(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}

fn startup() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608i32.to_be_bytes()); // protocol 3.0
    cstr(&mut body, "user");
    cstr(&mut body, "fuzz");
    body.push(0);
    let mut m = ((body.len() + 4) as i32).to_be_bytes().to_vec();
    m.extend_from_slice(&body);
    m
}

/// Valid extended-protocol messages, to be mutated.
fn valid_messages() -> Vec<Vec<u8>> {
    let mut parse = Vec::new();
    cstr(&mut parse, "s1");
    cstr(&mut parse, "SELECT $1::bigint + 1");
    parse.extend_from_slice(&1i16.to_be_bytes());
    parse.extend_from_slice(&20i32.to_be_bytes());
    let mut bind = Vec::new();
    cstr(&mut bind, "");
    cstr(&mut bind, "s1");
    bind.extend_from_slice(&1i16.to_be_bytes());
    bind.extend_from_slice(&0i16.to_be_bytes());
    bind.extend_from_slice(&1i16.to_be_bytes());
    bind.extend_from_slice(&2i32.to_be_bytes());
    bind.extend_from_slice(b"41");
    bind.extend_from_slice(&1i16.to_be_bytes());
    bind.extend_from_slice(&0i16.to_be_bytes());
    let mut describe = vec![b'S'];
    cstr(&mut describe, "s1");
    let mut execute = Vec::new();
    cstr(&mut execute, "");
    execute.extend_from_slice(&0i32.to_be_bytes());
    let mut query = Vec::new();
    cstr(&mut query, "SELECT 1");
    let mut close = vec![b'S'];
    cstr(&mut close, "s1");
    vec![
        msg(b'P', &parse),
        msg(b'B', &bind),
        msg(b'D', &describe),
        msg(b'E', &execute),
        msg(b'S', &[]),
        msg(b'H', &[]),
        msg(b'Q', &query),
        msg(b'C', &close),
    ]
}

fn mutate_bytes(rng: &mut Rng, m: &[u8]) -> Vec<u8> {
    let mut b = m.to_vec();
    match rng.below(5) {
        0 if !b.is_empty() => {
            let i = rng.below(b.len() as u64) as usize;
            b[i] = rng.next_u64() as u8;
        }
        1 if b.len() > 5 => {
            // lie about a length or count field
            let i = 1 + rng.below(b.len() as u64 - 4) as usize;
            let v = [0i32, -1, 1, i32::MAX, i32::MIN, 3, 65535][rng.below(7) as usize];
            b[i..i + 4].copy_from_slice(&v.to_be_bytes());
            // keep the frame length honest sometimes, so the body parser is reached
            if rng.chance(70) {
                let len = (b.len() - 1) as i32;
                b[1..5].copy_from_slice(&len.to_be_bytes());
            }
        }
        2 => b.truncate(rng.below(b.len() as u64 + 1) as usize),
        3 => {
            let n = rng.below(32) as usize;
            b.extend(rng.bytes(n));
        }
        _ => {}
    }
    b
}

#[test]
fn wire_protocol_survives_mutated_messages() {
    let iters = env_u64("LOOPDB_FUZZ_WIRE_ITERS", 400);
    let panics = quiet_panics();
    let dir = TempDir::new("fuzz-wire");
    let db = Database::open(dir.path().join("w.db"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let max_conns = 8;
    std::thread::spawn(move || Server::new(db, max_conns).serve(listener));

    let mut rng = Rng::new(env_u64("LOOPDB_FUZZ_SEED", 1) ^ 0x57173);
    let base = valid_messages();
    for _ in 0..iters {
        let Ok(mut c) = TcpStream::connect(addr) else {
            continue;
        };
        c.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut out = startup();
        for _ in 0..1 + rng.below(6) {
            let m = &base[rng.below(base.len() as u64) as usize];
            out.extend(if rng.chance(60) {
                mutate_bytes(&mut rng, m)
            } else {
                m.clone()
            });
        }
        let _ = c.write_all(&out);
        let mut sink = [0u8; 4096];
        while let Ok(n) = c.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
    }
    // Give connection threads time to finish, then the server must still be
    // healthy: no panic, and every connection slot was released.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        panics.load(Ordering::SeqCst),
        0,
        "a connection thread panicked (see stderr)"
    );
    let mut alive = Vec::new();
    for _ in 0..max_conns {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(&startup()).unwrap();
        let mut q = Vec::new();
        cstr(&mut q, "SELECT 1");
        c.write_all(&msg(b'Q', &q)).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        // Two ReadyForQuery: after startup and after the query. A leaked slot
        // shows up as "too many clients" and the server closing the socket.
        while got.windows(6).filter(|w| *w == b"Z\0\0\0\x05I").count() < 2 {
            let n = c.read(&mut buf).unwrap();
            assert!(
                n > 0,
                "server refused or closed a connection after fuzzing (leaked slot?): {:?}",
                String::from_utf8_lossy(&got)
            );
            got.extend_from_slice(&buf[..n]);
        }
        alive.push(c);
    }
    println!("wire fuzz: {iters} connections of mutated messages, server healthy, {max_conns} slots free");
}

/// Subqueries nest whole statements (docs/loopdb/21, 24): too deep is
/// 54001 from the parser, and the deepest accepted nesting must get
/// through privilege checks, planning and execution on a 2 MiB stack (a
/// server session thread's). WITH names nest deeper than the text, and
/// multiply: the planner bounds both.
#[test]
fn nested_subqueries_are_bounded() {
    let wrap = |n: usize| {
        format!(
            "SELECT 1 FROM t WHERE {}1 = 1{}",
            "EXISTS (SELECT 1 FROM t WHERE ".repeat(n),
            ")".repeat(n)
        )
    };
    let too_deep = wrap(100_000);
    let r = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || parse_sql(&too_deep).map(|_| ()).map_err(|e| e.sqlstate()))
        .unwrap()
        .join()
        .expect("deep subqueries: panicked");
    assert_eq!(r, Err("54001"));
    // The deepest nesting the parser accepts.
    let accepted = (1..MAX_EXPR_DEPTH)
        .rev()
        .find(|&n| parse_sql(&wrap(n)).is_ok())
        .unwrap();
    assert!(accepted >= 8, "{accepted}");
    let sql = wrap(accepted);
    let state = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let dir = TempDir::new("fuzz-deep-sub");
            let db = Database::open(dir.path().join("d.db"), Options::default()).unwrap();
            let mut s = Session::new(db.clone());
            s.query("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
            s.query("INSERT INTO t VALUES (1)").unwrap();
            s.query("GRANT SELECT ON t TO eve").unwrap();
            let su = s.query(&sql).map(|_| ()).map_err(|e| e.sqlstate());
            // A superuser skips the privilege check, which walks every
            // subquery: run it as an ordinary user too.
            let mut eve = Session::with_identity(
                db,
                Identity {
                    name: "eve".into(),
                    superuser: false,
                    accounts: None,
                },
            );
            let user = eve.query(&sql).map(|_| ()).map_err(|e| e.sqlstate());
            assert_eq!(su, user);
            su
        })
        .unwrap()
        .join()
        .expect("deepest accepted subqueries: overflowed or panicked");
    assert_eq!(state, Ok(()), "the deepest accepted nesting runs");

    // WITH: a chain longer than any nesting, and names used twice each
    // (2^n plans), are refused quickly, not a stack overflow or a hang.
    let chain = |n: usize, uses: &str| {
        let mut w = vec!["c0 AS (SELECT id FROM t)".to_string()];
        for i in 1..n {
            w.push(format!(
                "c{i} AS (SELECT a.id FROM {})",
                uses.replace('#', &format!("c{}", i - 1))
            ));
        }
        format!("WITH {} SELECT count(*) FROM c{}", w.join(", "), n - 1)
    };
    let states = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let dir = TempDir::new("fuzz-cte");
            let db = Database::open(dir.path().join("d.db"), Options::default()).unwrap();
            let mut s = Session::new(db);
            s.query("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
            let mut run = |sql: String| {
                let t = std::time::Instant::now();
                let r = s.query(&sql).map(|_| ()).map_err(|e| e.sqlstate());
                assert!(t.elapsed().as_secs() < 10, "took {:?}", t.elapsed());
                r
            };
            [
                run(chain(100, "# AS a")),
                run(chain(5_000, "# AS a")),
                run(chain(40, "# AS a, # AS b")),
            ]
        })
        .unwrap()
        .join()
        .expect("WITH chains: overflowed or panicked");
    assert_eq!(states, [Ok(()), Err("54001"), Err("54001")]);
}
