//! Power-loss simulation: record every write / truncate / fsync of a workload,
//! then rebuild the disk states a power cut could leave and recover from each.
//!
//! A process kill (the crash harness, the chaos test) keeps the OS page cache,
//! so it cannot show whether fsync is called in the right places. Here the
//! "disk" after a cut at trace position `c` is, per file:
//!
//! ```text
//!   ops of the file up to its last fsync before c   → always on disk
//!   ops of the file after that fsync, up to c        → each one: kept, lost,
//!                                                     or (writes) torn at
//!                                                     512-byte sectors
//! ```
//!
//! Every position of the trace is a cut point, each with the "all lost" and
//! "all kept" extremes plus seeded random mixes. After `Database::open` runs
//! recovery on that state:
//!
//! * every transaction acknowledged before the cut is fully present
//!   (durability);
//! * every transaction is fully present or fully absent, and the present ones
//!   form a prefix of the commit order (atomicity, no holes);
//! * the counter row equals the last present transaction (no stale page).
//!
//! Not modelled: directory entries (file creation/rename is assumed durable;
//! `sync_parent_dir` covers it on Linux), reordering across different files
//! inside one fsync window (each file is cut independently, which is more
//! permissive, not less), and drives that lie about flushes.

mod common;

use common::{Rng, TempDir};
use loopdb::fileio::trace::{self, Op};
use loopdb::{wal_path_for, BTree, Database, Options, Stats, CATALOG_ROOT};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The I/O trace is process-wide: one recording at a time.
static TRACE: Mutex<()> = Mutex::new(());

const TXNS: u64 = 40;
const KEYS_PER_TXN: u64 = 3;
const SECTOR: usize = 512;

fn key(n: u64, j: u64) -> Vec<u8> {
    format!("t{n:04}-{j}").into_bytes()
}

fn value(n: u64, j: u64) -> Vec<u8> {
    // ~300 bytes: enough to split leaves and touch several pages per commit.
    let mut v = format!("value-{n}-{j}-").into_bytes();
    v.resize(300, b'a' + (n % 26) as u8);
    v
}

fn options() -> Options {
    Options {
        cache_pages: 64,
        // Checkpoint (main-file writes + fsync, then WAL reset) every few
        // commits, so cuts land inside checkpoints and resets too.
        checkpoint_after_frames: 6,
        ..Options::default()
    }
}

/// Runs the workload with tracing on. Mark(n) = transaction n was acknowledged.
fn record_workload(dir: &Path) -> Vec<Op> {
    trace::start(dir);
    {
        let db = Database::open(dir.join("p.db"), options()).expect("open");
        let tree = BTree::open(CATALOG_ROOT);
        for n in 1..=TXNS {
            let mut tx = db.begin_write().expect("begin");
            for j in 0..KEYS_PER_TXN {
                tree.insert(&mut tx, &key(n, j), &value(n, j))
                    .expect("insert");
            }
            // Overwrite the same row every time: a stale page would show here.
            tree.insert(&mut tx, b"counter", n.to_string().as_bytes())
                .expect("counter");
            tx.commit().expect("commit");
            trace::mark(n);
        }
    }
    trace::stop()
}

/// Same transactions from several threads, so commits share fsyncs. Transaction
/// n is the n-th to own the writer slot. A reader also marks every value it
/// sees: whatever was shown to anyone must survive, not only what was acked.
fn record_concurrent_workload(dir: &Path) -> (Vec<Op>, Stats) {
    // A slow disk: guarantees that commits pile up behind an fsync.
    trace::set_sync_hook(
        dir,
        Arc::new(|_| {
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        }),
    );
    trace::start(dir);
    let opts = Options {
        checkpoint_after_frames: 30,
        ..options()
    };
    let db = Database::open(dir.join("p.db"), opts).expect("open");
    let tree = BTree::open(CATALOG_ROOT);
    let counter = |v: Option<Vec<u8>>| -> u64 {
        v.map_or(0, |v| String::from_utf8(v).unwrap().parse().unwrap())
    };
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| loop {
                let mut tx = db.begin_write().expect("begin");
                let n = counter(tree.get(&tx, b"counter").unwrap()) + 1;
                if n > TXNS {
                    break;
                }
                for j in 0..KEYS_PER_TXN {
                    tree.insert(&mut tx, &key(n, j), &value(n, j)).unwrap();
                }
                tree.insert(&mut tx, b"counter", n.to_string().as_bytes())
                    .unwrap();
                tx.commit().expect("commit");
                trace::mark(n);
            });
        }
        s.spawn(|| loop {
            let seen = counter(tree.get(&db.begin_read(), b"counter").unwrap());
            trace::mark(seen);
            if seen == TXNS {
                break;
            }
            std::thread::sleep(Duration::from_micros(500));
        });
    });
    let stats = db.stats();
    drop(db);
    trace::clear_sync_hook(dir);
    (trace::stop(), stats)
}

#[derive(Clone, Copy, Debug)]
enum Fate {
    AllLost,
    AllKept,
    Random(u64),
}

fn op_path(op: &Op) -> Option<&PathBuf> {
    match op {
        Op::Write { path, .. } | Op::SetLen { path, .. } | Op::Sync { path, .. } => Some(path),
        Op::Mark(_) => None,
    }
}

fn apply(img: &mut Vec<u8>, op: &Op, sectors: Option<&[bool]>) {
    match op {
        Op::Write { offset, data, .. } => {
            let end = *offset as usize + data.len();
            if img.len() < end {
                img.resize(end, 0);
            }
            match sectors {
                None => img[*offset as usize..end].copy_from_slice(data),
                Some(keep) => {
                    for (i, chunk) in data.chunks(SECTOR).enumerate() {
                        if keep[i] {
                            let at = *offset as usize + i * SECTOR;
                            img[at..at + chunk.len()].copy_from_slice(chunk);
                        }
                    }
                }
            }
        }
        Op::SetLen { len, .. } => img.resize(*len as usize, 0),
        Op::Sync { .. } | Op::Mark(_) => {}
    }
}

/// The content of every file after a power cut right after `ops[..cut]`.
fn disk_after_cut(ops: &[Op], cut: usize, fate: Fate) -> HashMap<PathBuf, Vec<u8>> {
    let mut rng = Rng::new(match fate {
        Fate::Random(s) => s,
        _ => 0,
    });
    let mut files: HashMap<PathBuf, Vec<u8>> = HashMap::new();
    let mut last_sync: HashMap<PathBuf, usize> = HashMap::new();
    for op in &ops[..cut] {
        if let Some(p) = op_path(op) {
            files.entry(p.clone()).or_default();
            if let Op::Sync { covers, .. } = op {
                last_sync.insert(p.clone(), *covers);
            }
        }
    }
    for (i, op) in ops[..cut].iter().enumerate() {
        let Some(p) = op_path(op) else { continue };
        let durable = last_sync.get(p).is_some_and(|&s| i < s);
        let img = files.get_mut(p).unwrap();
        if durable {
            apply(img, op, None);
            continue;
        }
        match fate {
            Fate::AllLost => {}
            Fate::AllKept => apply(img, op, None),
            Fate::Random(_) => match (op, rng.below(4)) {
                (_, 0) => {} // never reached the disk
                (Op::Write { data, .. }, 1) => {
                    // torn: an arbitrary subset of its sectors made it
                    let keep: Vec<bool> = (0..data.len().div_ceil(SECTOR))
                        .map(|_| rng.chance(50))
                        .collect();
                    apply(img, op, Some(&keep));
                }
                _ => apply(img, op, None),
            },
        }
    }
    files
}

fn acked_before(ops: &[Op], cut: usize) -> u64 {
    ops[..cut]
        .iter()
        .filter_map(|op| match op {
            Op::Mark(n) => Some(*n),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Recover from one simulated disk state and check the invariants.
fn check_state(
    work: &Path,
    src_dir: &Path,
    files: &HashMap<PathBuf, Vec<u8>>,
    acked: u64,
    what: &str,
) {
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work).unwrap();
    for (path, bytes) in files {
        let name = path
            .strip_prefix(src_dir)
            .expect("traced file under the workload dir");
        std::fs::write(work.join(name), bytes).unwrap();
    }
    let db = Database::open(work.join("p.db"), options())
        .unwrap_or_else(|e| panic!("{what}: recovery failed: {e}"));
    let tree = BTree::open(CATALOG_ROOT);
    let r = db.begin_read();

    let mut last_present = 0;
    for n in 1..=TXNS {
        let present = (0..KEYS_PER_TXN)
            .filter(|&j| match tree.get(&r, &key(n, j)).unwrap() {
                Some(v) => {
                    assert_eq!(v, value(n, j), "{what}: txn {n} key {j} has a wrong value");
                    true
                }
                None => false,
            })
            .count() as u64;
        match present {
            0 => {}
            KEYS_PER_TXN => {
                assert_eq!(
                    last_present,
                    n - 1,
                    "{what}: txn {n} present after a missing one"
                );
                last_present = n;
            }
            k => panic!("{what}: txn {n} partially present ({k}/{KEYS_PER_TXN})"),
        }
    }
    assert!(
        last_present >= acked,
        "{what}: acked txn {} lost (only 1..={last_present} survived)",
        acked
    );
    let counter = tree.get(&r, b"counter").unwrap();
    let expect = (last_present > 0).then(|| last_present.to_string().into_bytes());
    assert_eq!(
        counter, expect,
        "{what}: counter row does not match the last transaction"
    );
}

/// Cut the power at every position of the trace; returns the states checked.
fn check_every_cut(ops: &[Op], src: &Path, work: &Path) -> u64 {
    // Random mixes per cut point, on top of the two extremes.
    // LOOPDB_POWERLOSS_MIXES=20 for a longer run.
    let mixes: u64 = std::env::var("LOOPDB_POWERLOSS_MIXES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let mut states = 0;
    for cut in 0..=ops.len() {
        let acked = acked_before(ops, cut);
        let fates = [Fate::AllLost, Fate::AllKept]
            .into_iter()
            .chain((0..mixes).map(|s| Fate::Random(cut as u64 * 1000 + s)));
        for fate in fates {
            let files = disk_after_cut(ops, cut, fate);
            check_state(
                work,
                src,
                &files,
                acked,
                &format!("cut {cut}/{} {fate:?}", ops.len()),
            );
            states += 1;
        }
    }
    states
}

#[test]
fn every_acknowledged_transaction_survives_every_simulated_power_cut() {
    let src = TempDir::new("powerloss-src");
    let work = TempDir::new("powerloss-work");
    let ops = {
        let _t = TRACE.lock().unwrap_or_else(|e| e.into_inner());
        record_workload(src.path())
    };

    let syncs = ops.iter().filter(|o| matches!(o, Op::Sync { .. })).count();
    let writes = ops.iter().filter(|o| matches!(o, Op::Write { .. })).count();
    let wal = wal_path_for(&src.path().join("p.db"));
    let main_syncs = ops
        .iter()
        .filter(|o| matches!(o, Op::Sync { path, .. } if *path != wal))
        .count();
    // Count WAL resets (a new header, written at offset 0), not main-file
    // fsyncs: a mutation that drops the checkpoint fsync must fail the
    // recovery checks below, not this precondition.
    let wal_resets = ops
        .iter()
        .filter(|o| matches!(o, Op::Write { path, offset: 0, .. } if *path == wal))
        .count();
    assert!(
        wal_resets > 3,
        "the workload must checkpoint and reset the WAL several times (got {wal_resets})"
    );

    let states = check_every_cut(&ops, src.path(), work.path());
    println!(
        "power-loss simulation: {} ops ({writes} writes, {syncs} fsyncs, {main_syncs} on the main file), \
         {wal_resets} WAL resets, {states} disk states recovered, all acked transactions present",
        ops.len()
    );
}

#[test]
fn group_commit_survives_every_simulated_power_cut() {
    let src = TempDir::new("powerloss-group-src");
    let work = TempDir::new("powerloss-group-work");
    let (ops, stats) = {
        let _t = TRACE.lock().unwrap_or_else(|e| e.into_inner());
        record_concurrent_workload(src.path())
    };
    assert!(
        stats.commit_fsyncs * 3 < stats.commits * 2,
        "commits were not grouped: {} fsyncs for {} commits",
        stats.commit_fsyncs,
        stats.commits
    );
    assert!(stats.wal_resets > 0, "the workload must reset the WAL");
    let states = check_every_cut(&ops, src.path(), work.path());
    println!(
        "group commit power-loss: {} commits in {} fsyncs, {} WAL resets, {states} disk states recovered",
        stats.commits, stats.commit_fsyncs, stats.wal_resets
    );
}

/// A process killed between write and fsync leaves committed-looking frames
/// that exist only in the page cache. Recovery accepts them, so it has to
/// fsync the WAL before its checkpoint touches the main file: otherwise a
/// power cut during that checkpoint leaves half of a transaction there and no
/// WAL to repair it.
#[test]
fn recovery_syncs_the_wal_before_touching_the_main_file() {
    let a = TempDir::new("powerloss-reopen-a");
    let b = TempDir::new("powerloss-reopen-b");
    let db = Database::open(a.path().join("p.db"), Options::default()).unwrap();
    let mut tx = db.begin_write().unwrap();
    BTree::open(CATALOG_ROOT)
        .insert(&mut tx, b"k", b"v")
        .unwrap();
    tx.commit().unwrap();
    // The files of a live database = what a killed process leaves behind.
    let main = b.path().join("p.db");
    let wal = wal_path_for(&main);
    std::fs::copy(a.path().join("p.db"), &main).unwrap();
    std::fs::copy(wal_path_for(&a.path().join("p.db")), &wal).unwrap();

    let _t = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    trace::start(b.path());
    drop(Database::open(&main, Options::default()).unwrap());
    let ops = trace::stop();
    let first_main_write = ops
        .iter()
        .position(|o| matches!(o, Op::Write { path, .. } if *path == main))
        .expect("recovery must checkpoint");
    assert!(
        ops[..first_main_write]
            .iter()
            .any(|o| matches!(o, Op::Sync { path, .. } if *path == wal)),
        "main file written before the recovered WAL was fsynced"
    );
}
