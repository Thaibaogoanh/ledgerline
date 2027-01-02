//! Commit throughput of loopdb-server over the PostgreSQL protocol.
//!
//! ```text
//! loopdb-pgbench [--addr 127.0.0.1:5433] [--mode autocommit|batch|txn|pipeline] \
//!     <seconds> <connections...>
//! loopdb-pgbench [--addr ...] --setup
//! ```
//!
//! `--setup` creates the table (and waits for the server to accept
//! connections). Each connection then loops on one inserted row:
//! - `autocommit`: `INSERT ...` alone, one round trip, the server's implicit
//!   transaction;
//! - `batch`: `BEGIN; INSERT ...; COMMIT` in one message, one round trip;
//! - `txn`: `BEGIN`, `INSERT ...`, `COMMIT` as three messages, each sent
//!   after the previous reply: the transaction holds the writer slot (taken
//!   at the INSERT) across a network round trip;
//! - `pipeline`: the same three messages in one write(2), without waiting
//!   (libpq's pipeline mode, with simple queries): the server finds COMMIT
//!   already buffered, and answers all three in one write(2).
//!
//! Latency is from sending the first message to the COMMIT's ReadyForQuery.
//! Errors (a busy writer slot, say) are counted, not retried. See
//! docs/kernel/03-ebpf-fsync-latency.md §12 and §13.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Conn {
    s: TcpStream,
}

impl Conn {
    fn connect(addr: &str) -> std::io::Result<Conn> {
        let s = TcpStream::connect(addr)?;
        s.set_nodelay(true)?;
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes()); // protocol 3.0
        for part in ["user", "bench", "database", "bench"] {
            body.extend_from_slice(part.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut c = Conn { s };
        c.s.write_all(&((body.len() + 4) as i32).to_be_bytes())?;
        c.s.write_all(&body)?;
        match c.until_ready()? {
            None => Ok(c),
            Some(e) => Err(std::io::Error::other(format!("startup refused: {e}"))),
        }
    }

    /// Read up to ReadyForQuery; the first error's SQLSTATE, if any.
    fn until_ready(&mut self) -> std::io::Result<Option<String>> {
        let mut err = None;
        loop {
            let mut h = [0u8; 5];
            self.s.read_exact(&mut h)?;
            let len = i32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
            let mut body = vec![0; len.saturating_sub(4)];
            self.s.read_exact(&mut body)?;
            match h[0] {
                b'Z' => return Ok(err),
                b'E' if err.is_none() => {
                    err = body
                        .split(|&b| b == 0)
                        .find(|f| f.first() == Some(&b'C'))
                        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned());
                }
                _ => {}
            }
        }
    }

    /// One simple query message; the first error of its statements.
    fn query(&mut self, sql: &str) -> std::io::Result<Option<String>> {
        self.pipeline(&[sql])
    }

    /// One simple query message per statement, all in one write(2), then
    /// every reply; the first error.
    fn pipeline(&mut self, sqls: &[&str]) -> std::io::Result<Option<String>> {
        let mut m = Vec::new();
        for sql in sqls {
            m.push(b'Q');
            m.extend_from_slice(&((sql.len() + 5) as i32).to_be_bytes());
            m.extend_from_slice(sql.as_bytes());
            m.push(0);
        }
        self.s.write_all(&m)?;
        let mut err = None;
        for _ in sqls {
            let e = self.until_ready()?;
            err = err.or(e);
        }
        Ok(err)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Autocommit,
    Batch,
    Txn,
    Pipeline,
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut addr = "127.0.0.1:5433".to_string();
    let mut mode = Mode::Autocommit;
    let mut setup = false;
    while let Some(a) = args.first().filter(|a| a.starts_with("--")).cloned() {
        args.remove(0);
        match a.as_str() {
            "--setup" => setup = true,
            "--addr" => addr = args.remove(0),
            "--mode" => {
                mode = match args.remove(0).as_str() {
                    "autocommit" => Mode::Autocommit,
                    "batch" => Mode::Batch,
                    "txn" => Mode::Txn,
                    "pipeline" => Mode::Pipeline,
                    m => panic!("unknown mode {m}"),
                }
            }
            other => panic!("unknown option {other}"),
        }
    }
    if setup {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut c = loop {
            match Conn::connect(&addr) {
                Ok(c) => break c,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => panic!("cannot connect to {addr}: {e}"),
            }
        };
        let e = c
            .query("CREATE TABLE bench (id BIGINT PRIMARY KEY, conn BIGINT, v TEXT)")
            .unwrap();
        assert!(e.is_none(), "create table: {e:?}");
        return;
    }
    let secs: u64 = args.first().map_or(5, |s| s.parse().expect("seconds"));
    let steps: Vec<usize> = args
        .iter()
        .skip(1)
        .map(|s| s.parse().expect("connections"))
        .collect();
    let mode_name = match mode {
        Mode::Autocommit => "autocommit",
        Mode::Batch => "batch",
        Mode::Txn => "txn",
        Mode::Pipeline => "pipeline",
    };
    println!("mode {mode_name}");
    println!("conns  commits/s   p50 ms   p99 ms  commits  errors");
    let payload = "x".repeat(100);
    // Keys unique across connections, steps and runs on the same table.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let next_id = AtomicU64::new(now.as_secs() << 24);
    let first_error: Mutex<Option<String>> = Mutex::new(None);
    for conns in steps {
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let results: Vec<(Vec<f64>, u64)> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..conns)
                .map(|c| {
                    let (stop, addr, payload) = (&stop, &addr, &payload);
                    let (next_id, first_error) = (&next_id, &first_error);
                    s.spawn(move || {
                        let mut conn = Conn::connect(addr).expect("connect");
                        let (mut lat, mut errors) = (Vec::new(), 0u64);
                        while !stop.load(Ordering::Relaxed) {
                            let id = next_id.fetch_add(1, Ordering::Relaxed);
                            let insert =
                                format!("INSERT INTO bench VALUES ({id}, {c}, '{payload}')");
                            let t0 = Instant::now();
                            let err = match mode {
                                Mode::Autocommit => conn.query(&insert),
                                Mode::Batch => conn.query(&format!("BEGIN; {insert}; COMMIT")),
                                Mode::Txn => conn
                                    .query("BEGIN")
                                    .and_then(|e| Ok(e.or(conn.query(&insert)?)))
                                    .and_then(|e| Ok(e.or(conn.query("COMMIT")?))),
                                Mode::Pipeline => conn.pipeline(&["BEGIN", &insert, "COMMIT"]),
                            }
                            .expect("connection lost");
                            match err {
                                None => lat.push(t0.elapsed().as_secs_f64() * 1000.0),
                                Some(code) => {
                                    errors += 1;
                                    first_error.lock().unwrap().get_or_insert(code);
                                    // Leave a failed explicit transaction.
                                    if mode == Mode::Txn {
                                        let _ = conn.query("ROLLBACK");
                                    }
                                }
                            }
                        }
                        (lat, errors)
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_secs(secs));
            stop.store(true, Ordering::Relaxed);
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        let elapsed = started.elapsed().as_secs_f64();
        let errors: u64 = results.iter().map(|r| r.1).sum();
        let mut lat: Vec<f64> = results.into_iter().flat_map(|r| r.0).collect();
        lat.sort_by(f64::total_cmp);
        let p = |q: f64| {
            lat.get(((lat.len().max(1) - 1) as f64 * q) as usize)
                .copied()
        };
        println!(
            "{conns:5}  {:9.0}  {:7.2}  {:7.2}  {:7}  {errors:6}",
            lat.len() as f64 / elapsed,
            p(0.5).unwrap_or(0.0),
            p(0.99).unwrap_or(0.0),
            lat.len()
        );
        if let Some(code) = first_error.lock().unwrap().take() {
            println!("first error: SQLSTATE {code}");
        }
    }
}
