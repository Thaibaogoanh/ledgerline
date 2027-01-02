//! Commit throughput of the storage engine under concurrent writers.
//!
//! ```text
//! cargo run --release --bin loopdb-bench -- [--commit-delay-us N] [--commit-siblings N] \
//!     <dir> [seconds per step] [threads...]
//! ```
//!
//! Every thread loops: begin, insert one 100-byte row, commit (durable). The
//! file system under <dir> decides the result: use the disk you care about.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use loopdb::{BTree, Database, Options, CATALOG_ROOT};

fn main() {
    let mut args: Vec<String> = std::env::args().collect();
    let mut delay = Duration::ZERO;
    let mut siblings = Options::default().commit_siblings;
    while args.len() > 2 && args[1].starts_with("--") {
        let value: u64 = args[2].parse().expect("a number");
        match args[1].as_str() {
            "--commit-delay-us" => delay = Duration::from_micros(value),
            "--commit-siblings" => siblings = value as usize,
            other => panic!("unknown option {other}"),
        }
        args.drain(1..3);
    }
    let dir = args.get(1).cloned().unwrap_or_else(|| "bench-data".into());
    let secs: u64 = args.get(2).map_or(5, |s| s.parse().expect("seconds"));
    let mut steps: Vec<usize> = args
        .iter()
        .skip(3)
        .map(|s| s.parse().expect("threads"))
        .collect();
    if steps.is_empty() {
        steps = vec![1, 2, 4, 8, 16, 32];
    }
    std::fs::create_dir_all(&dir).unwrap();

    println!(
        "commit_delay {} us, commit_siblings {siblings}",
        delay.as_micros()
    );
    println!("threads  commits/s   p50 ms   p99 ms  commits  commit fsyncs  commits/fsync  delays");
    for threads in steps {
        let path = format!("{dir}/bench-{}-{threads}.db", std::process::id());
        let opts = Options {
            writer_wait: Duration::from_secs(60),
            commit_delay: delay,
            commit_siblings: siblings,
            ..Options::default()
        };
        let db = Database::open(&path, opts).expect("open");
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let mut lat: Vec<f64> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|t| {
                    let (db, stop) = (&db, &stop);
                    s.spawn(move || {
                        let tree = BTree::open(CATALOG_ROOT);
                        let mut lat = Vec::new();
                        for n in 0u64.. {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let t0 = Instant::now();
                            let mut tx = db.begin_write().expect("begin");
                            let key = format!("t{t:03}-{n:09}");
                            tree.insert(&mut tx, key.as_bytes(), &[b'x'; 100])
                                .expect("insert");
                            tx.commit().expect("commit");
                            lat.push(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        lat
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_secs(secs));
            stop.store(true, Ordering::Relaxed);
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        let elapsed = started.elapsed().as_secs_f64();
        lat.sort_by(f64::total_cmp);
        let p = |q: f64| lat[((lat.len() - 1) as f64 * q) as usize];
        // The database's own count of WAL fsyncs for commits: fewer than
        // commits when group commit shared them (docs/loopdb/11).
        let st = db.stats();
        println!(
            "{threads:7}  {:9.0}  {:7.2}  {:7.2}  {:7}  {:13}  {:13.2}  {:6}",
            lat.len() as f64 / elapsed,
            p(0.5),
            p(0.99),
            st.commits,
            st.commit_fsyncs,
            st.commits as f64 / st.commit_fsyncs.max(1) as f64,
            st.commit_delays
        );
        // A reset keeps the WAL file (docs/loopdb/03 §5.1): its size is the
        // high-water mark, not what is in it now.
        let wal_len = std::fs::metadata(format!("{path}-wal")).map_or(0, |m| m.len());
        println!("wal bytes: {wal_len}, resets {}", st.wal_resets);
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{path}-wal"));
    }
}
