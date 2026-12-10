//! Crash-injection harness: kill a writer process at random moments and
//! verify durability and atomicity after every restart.
//!
//! ```text
//! cargo run --release --bin loopdb-crashtest -- <dir> [rounds]
//! ```
//!
//! Each round:
//! 1. spawn a child that commits transactions from WRITERS threads, so that
//!    commits share fsyncs. The n-th transaction to own the writer slot in
//!    round r writes KEYS_PER_TXN keys `r{r}-t{n}-{j}`; after `commit()`
//!    returns, its thread prints `ACK n` and flushes stdout.
//! 2. the parent kills the child hard (TerminateProcess / SIGKILL) after a
//!    random delay, then reopens the database (running recovery).
//! 3. checks: every ACKed transaction is fully present (durability), and
//!    every transaction is either fully present or fully absent (atomicity),
//!    with no gap before the last present one (commit order).
//!
//! A process kill keeps data already handed to the OS (page cache). It does
//! not simulate power loss; see docs/loopdb/03-wal-and-recovery.md for what
//! fsync adds and how to test power loss with a VM.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loopdb::{BTree, Database, Options, CATALOG_ROOT};

const KEYS_PER_TXN: u32 = 5;
const WRITERS: u64 = 4;

fn key(round: u32, txn: u64, j: u32) -> Vec<u8> {
    format!("r{round:05}-t{txn:07}-{j}").into_bytes()
}

fn child(dir: &str, round: u32) -> ! {
    let db = Database::open(format!("{dir}/crash.db"), Options::default()).expect("open");
    let tree = BTree::open(CATALOG_ROOT);
    let next_txn = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..WRITERS {
            s.spawn(|| loop {
                let mut tx = db.begin_write().expect("begin");
                // Taken while holding the writer slot: n follows commit order.
                let n = next_txn.fetch_add(1, Ordering::Relaxed);
                for j in 0..KEYS_PER_TXN {
                    let v = format!("value-{round}-{n}-{j}");
                    tree.insert(&mut tx, &key(round, n, j), v.as_bytes())
                        .expect("insert");
                }
                tx.commit().expect("commit");
                let mut out = std::io::stdout().lock();
                writeln!(out, "ACK {n}").unwrap();
                out.flush().unwrap();
            });
        }
    });
    unreachable!()
}

/// Tiny deterministic PRNG for kill delays (no dependencies).
fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "child" {
        child(&args[2], args[3].parse().unwrap());
    }
    let dir = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "crashtest-data".into());
    let rounds: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(50);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let exe = std::env::current_exe().unwrap();
    let mut seed = 0x5EED_u64 ^ rounds as u64;
    let mut total_acked = 0u64;
    let mut total_unacked_but_durable = 0u64;
    let mut recovery_ms = Vec::new();
    let started = Instant::now();

    for round in 0..rounds {
        let mut child = Command::new(&exe)
            .args(["child", &dir, &round.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn child");

        let acked = Arc::new(Mutex::new(Vec::<u64>::new()));
        let reader = {
            let acked = acked.clone();
            let out = child.stdout.take().unwrap();
            std::thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(n) = line.strip_prefix("ACK ") {
                        acked.lock().unwrap().push(n.parse().unwrap());
                    }
                }
            })
        };

        std::thread::sleep(Duration::from_millis(30 + next(&mut seed) % 400));
        child.kill().expect("kill"); // hard kill, no destructors run
        child.wait().unwrap();
        reader.join().unwrap();
        let acked = acked.lock().unwrap().clone();

        // Recovery happens inside open().
        let t0 = Instant::now();
        let db = Database::open(format!("{dir}/crash.db"), Options::default()).expect("reopen");
        recovery_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let tree = BTree::open(CATALOG_ROOT);
        let r = db.begin_read();

        let present = |n: u64| -> u32 {
            (0..KEYS_PER_TXN)
                .filter(|&j| tree.get(&r, &key(round, n, j)).unwrap().is_some())
                .count() as u32
        };
        for &n in &acked {
            assert_eq!(
                present(n),
                KEYS_PER_TXN,
                "round {round}: ACKed txn {n} lost (durability)"
            );
        }
        // Every transaction before the highest ACK was appended before it, so it
        // must be there too, ACKed or not. Above it: at most the WRITERS - 1
        // others that were in flight, plus one already started by each thread.
        let last = acked.iter().max().map_or(0, |n| n + 1);
        for n in 0..last {
            assert_eq!(
                present(n),
                KEYS_PER_TXN,
                "round {round}: txn {n} missing below ACKed txn {}",
                last - 1
            );
        }
        let mut extra = last - acked.len() as u64;
        let mut gap = false;
        for n in last..last + 2 * WRITERS {
            match present(n) {
                0 => gap = true,
                KEYS_PER_TXN if !gap => extra += 1, // killed before printing ACK
                KEYS_PER_TXN => panic!("round {round}: txn {n} present after a missing one"),
                k => panic!(
                    "round {round}: txn {n} partially present ({k}/{KEYS_PER_TXN}) (atomicity)"
                ),
            }
        }
        total_acked += acked.len() as u64;
        total_unacked_but_durable += extra;
        println!(
            "round {round:4}: acked {:5}  committed-not-acked {extra}  recovery {:.1} ms  wal-bytes-discarded {}",
            acked.len(),
            recovery_ms.last().unwrap(),
            db.stats().wal_bytes_discarded_at_open
        );
    }

    recovery_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| recovery_ms[((recovery_ms.len() - 1) as f64 * q) as usize];
    println!("\nrounds: {rounds}, kills: {rounds}, acked transactions verified: {total_acked}");
    println!("committed but killed before ACK (allowed): {total_unacked_but_durable}");
    println!("durability violations: 0, atomicity violations: 0");
    println!(
        "recovery time: p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        p(0.5),
        p(0.99),
        recovery_ms.last().unwrap()
    );
    println!("total time: {:.1} s", started.elapsed().as_secs_f64());
}
