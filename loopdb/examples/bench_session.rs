//! In-process benchmark of the SQL layer (no network), to separate engine
//! cost from wire/TCP cost.
//!
//!     cargo run --release --example bench_session

use std::time::Instant;

use loopdb::sql::Session;
use loopdb::{Database, Options};

fn main() {
    let dir = std::env::temp_dir().join(format!("loopdb-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("b.db"), Options::default()).unwrap();
    let mut s = Session::new(db);
    s.query("CREATE TABLE acct (id BIGINT PRIMARY KEY, owner TEXT, balance BIGINT)")
        .unwrap();
    let n = 5000;

    let t = Instant::now();
    s.query("BEGIN").unwrap();
    for i in 0..n {
        s.query(&format!("INSERT INTO acct VALUES ({i}, 'user-{i}', 1000)"))
            .unwrap();
    }
    let parse_exec = t.elapsed();
    s.query("COMMIT").unwrap();
    let total = t.elapsed();
    println!(
        "{n} INSERTs in one txn: {:.1} us/row (commit {:.1} ms)",
        parse_exec.as_secs_f64() * 1e6 / n as f64,
        (total - parse_exec).as_secs_f64() * 1e3
    );

    let t = Instant::now();
    for i in 0..n {
        s.query(&format!(
            "SELECT balance FROM acct WHERE id = {}",
            (i * 7919) % n
        ))
        .unwrap();
    }
    println!(
        "point SELECT: {:.1} us/query",
        t.elapsed().as_secs_f64() * 1e6 / n as f64
    );

    let t = Instant::now();
    for i in 0..200 {
        s.query(&format!("INSERT INTO acct VALUES ({}, 'x', 1)", n + i))
            .unwrap();
    }
    println!(
        "autocommit INSERT: {:.0} us/commit",
        t.elapsed().as_secs_f64() * 1e6 / 200.0
    );
    let _ = std::fs::remove_dir_all(&dir);
}
