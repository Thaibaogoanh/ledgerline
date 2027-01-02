//! Group commit: many transactions, one fsync, and nothing shown to anyone
//! before it is durable. See docs/loopdb/11-group-commit.md.
//!
//! The fsync is held "in progress" with a hook, so the interleavings are
//! forced, not hoped for.

mod common;

use common::TempDir;
use loopdb::fileio::trace;
use loopdb::sql::session::Session;
use loopdb::{BTree, Database, Error, Options, CATALOG_ROOT};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LONG: Duration = Duration::from_secs(20);

/// Every fsync under `dir` announces itself, then waits for a verdict.
struct Gate {
    dir: std::path::PathBuf,
    entered: Receiver<()>,
    verdict: Sender<bool>,
}

impl Gate {
    fn install(dir: &Path) -> Gate {
        let (enter_tx, entered) = channel();
        let (verdict, verdict_rx) = channel::<bool>();
        let chans = Mutex::new((enter_tx, verdict_rx));
        trace::set_sync_hook(
            dir,
            Arc::new(move |_| {
                let c = chans.lock().unwrap();
                c.0.send(()).unwrap();
                // Bounded, so that a broken protocol fails instead of hanging.
                match c.1.recv_timeout(Duration::from_secs(5)) {
                    Ok(false) => Err(std::io::Error::other("injected fsync failure")),
                    _ => Ok(()),
                }
            }),
        );
        Gate {
            dir: dir.to_path_buf(),
            entered,
            verdict,
        }
    }
    fn wait_entered(&self) {
        self.entered.recv_timeout(LONG).expect("no fsync started");
    }
    fn finish(&self, ok: bool) {
        self.verdict.send(ok).unwrap();
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        trace::clear_sync_hook(&self.dir);
    }
}

fn put(db: &Database, k: &str) -> loopdb::Result<()> {
    let mut tx = db.begin_write()?;
    BTree::open(CATALOG_ROOT).insert(&mut tx, k.as_bytes(), b"v")?;
    tx.commit()
}

fn visible(db: &Database, k: &str) -> bool {
    BTree::open(CATALOG_ROOT)
        .get(&db.begin_read(), k.as_bytes())
        .unwrap()
        .is_some()
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + LONG;
    while !cond() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Spawn `put(k)` and wait until its frames are appended.
fn put_appended(db: &Database, k: &'static str) -> thread::JoinHandle<loopdb::Result<()>> {
    let before = db.stats().last_frame;
    let d = db.clone();
    let h = thread::spawn(move || put(&d, k));
    until("append", || db.stats().last_frame > before);
    h
}

#[test]
fn commits_that_arrive_during_an_fsync_share_the_next_one() {
    let dir = TempDir::new("gc-share");
    let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
    let start = db.stats();
    let gate = Gate::install(dir.path());

    let a = put_appended(&db, "a");
    gate.wait_entered(); // fsync #1 covers only `a`
    let rest = ["b", "c", "d", "e"].map(|k| put_appended(&db, k));

    // Appended, not durable: no reader may see any of them.
    assert!(["a", "b", "e"].iter().all(|k| !visible(&db, k)));

    gate.finish(true);
    a.join().unwrap().unwrap();
    gate.wait_entered(); // fsync #2 is running for b..e
    assert!(visible(&db, "a"));
    assert!(
        ["b", "c", "d", "e"].iter().all(|k| !visible(&db, k)),
        "frames appended during fsync #1 are not covered by it"
    );
    assert!(rest.iter().all(|h| !h.is_finished()));

    gate.finish(true);
    for h in rest {
        h.join().unwrap().unwrap();
    }
    assert!(["b", "c", "d", "e"].iter().all(|k| visible(&db, k)));
    let end = db.stats();
    assert_eq!(end.commits - start.commits, 5);
    assert_eq!(end.commit_fsyncs - start.commit_fsyncs, 2);
}

#[test]
fn a_failed_fsync_fails_the_whole_group_and_shows_nothing() {
    let dir = TempDir::new("gc-fail");
    let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
    put(&db, "before").unwrap();
    let gate = Gate::install(dir.path());
    let a = put_appended(&db, "a");
    gate.wait_entered();
    let b = put_appended(&db, "b");
    gate.finish(false);

    assert!(matches!(a.join().unwrap(), Err(Error::Io(_))));
    assert!(matches!(b.join().unwrap(), Err(Error::Poisoned)));
    assert!(visible(&db, "before"));
    assert!(!visible(&db, "a") && !visible(&db, "b"));
    assert!(matches!(put(&db, "c"), Err(Error::Poisoned)));
}

/// "Duplicate key" tells a client "already done". If the row it collided with
/// could still vanish in a power cut, the work would be lost for good.
#[test]
fn an_error_caused_by_an_undurable_row_waits_for_that_row() {
    for explicit in [false, true] {
        let dir = TempDir::new("gc-dup");
        let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
        Session::new(db.clone())
            .query("CREATE TABLE t (id BIGINT PRIMARY KEY)")
            .unwrap();
        let gate = Gate::install(dir.path());
        let before = db.stats().last_frame;
        let d = db.clone();
        let first = thread::spawn(move || Session::new(d).query("INSERT INTO t VALUES (1)"));
        until("append", || db.stats().last_frame > before);
        gate.wait_entered();

        let d = db.clone();
        let dup = thread::spawn(move || {
            let mut s = Session::new(d);
            if explicit {
                s.query("BEGIN").unwrap();
            }
            s.query("INSERT INTO t VALUES (1)")
        });
        thread::sleep(Duration::from_millis(150));
        assert!(
            !dup.is_finished(),
            "explicit={explicit}: the duplicate was reported before the original was durable"
        );
        // ...and it does not hold the writer slot while it waits.
        let tx = db.begin_write().unwrap();
        drop(tx);

        gate.finish(true);
        first.join().unwrap().unwrap();
        assert_eq!(dup.join().unwrap().unwrap_err().sqlstate(), "23505");
    }
}

#[test]
fn a_commit_without_changes_waits_for_what_it_read() {
    let dir = TempDir::new("gc-empty");
    let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
    let gate = Gate::install(dir.path());
    let a = put_appended(&db, "a");
    gate.wait_entered();
    let d = db.clone();
    let reader = thread::spawn(move || {
        let tx = d.begin_write().unwrap();
        let seen = BTree::open(CATALOG_ROOT).get(&tx, b"a").unwrap().is_some();
        tx.commit().unwrap();
        seen
    });
    thread::sleep(Duration::from_millis(150));
    assert!(!reader.is_finished());
    gate.finish(true);
    a.join().unwrap().unwrap();
    assert!(
        reader.join().unwrap(),
        "writers build on the appended state"
    );
}

#[test]
fn a_checkpoint_waits_until_the_wal_is_durable() {
    let dir = TempDir::new("gc-ckpt");
    let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
    let gate = Gate::install(dir.path());
    let a = put_appended(&db, "a");
    gate.wait_entered();
    let main_before = std::fs::read(dir.path().join("t.db")).unwrap();
    let d = db.clone();
    let ckpt = thread::spawn(move || d.checkpoint());
    thread::sleep(Duration::from_millis(150));
    assert!(!ckpt.is_finished());
    assert_eq!(
        std::fs::read(dir.path().join("t.db")).unwrap(),
        main_before,
        "main file changed before the WAL was fsynced"
    );
    trace::clear_sync_hook(dir.path()); // the checkpoint's own fsyncs run freely
    gate.finish(true);
    a.join().unwrap().unwrap();
    ckpt.join().unwrap().unwrap();
    assert!(visible(&db, "a"));
}

/// BEGIN takes no snapshot: two transactions that only write never conflict.
#[test]
fn explicit_write_transactions_queue_instead_of_failing() {
    let dir = TempDir::new("gc-begin");
    let db = Database::open(dir.path().join("t.db"), Options::default()).unwrap();
    let mut a = Session::new(db.clone());
    let mut b = Session::new(db.clone());
    a.query("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
    a.query("BEGIN").unwrap();
    b.query("BEGIN").unwrap();
    a.query("INSERT INTO t VALUES (1)").unwrap();
    a.query("COMMIT").unwrap();
    b.query("INSERT INTO t VALUES (2)").unwrap();
    b.query("COMMIT").unwrap();

    // A transaction that has read keeps its snapshot and must still conflict.
    b.query("BEGIN; SELECT id FROM t").unwrap();
    a.query("INSERT INTO t VALUES (3)").unwrap();
    let e = b.query("INSERT INTO t VALUES (4)").unwrap_err();
    assert_eq!(e.sqlstate(), "40001");
}

/// Three commits: `a` alone in fsync #1; `b` appended during it; `c` open
/// (holding the writer slot) when fsync #1 ends. With commit_delay, b's
/// leader waits, c appends meanwhile and shares fsync #2; without it, c
/// needs fsync #3. Returns (commits, fsyncs, delays).
fn delayed_group(delay: Duration, siblings: usize) -> (u64, u64, u64) {
    let dir = TempDir::new("gc-delay");
    let opts = Options {
        commit_delay: delay,
        commit_siblings: siblings,
        ..Options::default()
    };
    let db = Database::open(dir.path().join("t.db"), opts).unwrap();
    let start = db.stats();
    let gate = Gate::install(dir.path());

    let a = put_appended(&db, "a");
    gate.wait_entered(); // fsync #1: only a (no one else was open)
    let b = put_appended(&db, "b");
    // c begins (and waits for the slot behind nobody), then holds it.
    let (go_tx, go_rx) = channel::<()>();
    let (began_tx, began_rx) = channel::<()>();
    let d = db.clone();
    let c = thread::spawn(move || {
        let mut tx = d.begin_write()?;
        began_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        BTree::open(CATALOG_ROOT).insert(&mut tx, b"c", b"v")?;
        tx.commit()
    });
    began_rx.recv_timeout(LONG).unwrap();

    gate.finish(true); // fsync #1 done: b leads the next one
    a.join().unwrap().unwrap();
    if delay.is_zero() || siblings > 1 {
        // No wait: fsync #2 starts at once and covers only b.
        gate.wait_entered();
        let before = db.stats().last_frame;
        go_tx.send(()).unwrap();
        until("c appended", || db.stats().last_frame > before);
        gate.finish(true); // #2
        b.join().unwrap().unwrap();
        gate.wait_entered();
        gate.finish(true); // #3, for c
    } else {
        // b's leader is sleeping: c appends into its group.
        until("leader waiting", || db.stats().commit_delays == 1);
        go_tx.send(()).unwrap();
        gate.wait_entered();
        gate.finish(true); // #2 covers b and c
        b.join().unwrap().unwrap();
    }
    c.join().unwrap().unwrap();
    assert!(["a", "b", "c"].iter().all(|k| visible(&db, k)));
    let end = db.stats();
    (
        end.commits - start.commits,
        end.commit_fsyncs - start.commit_fsyncs,
        end.commit_delays - start.commit_delays,
    )
}

#[test]
fn commit_delay_lets_a_transaction_about_to_commit_join_the_group() {
    // A long delay, so that c surely appends while the leader waits.
    assert_eq!(delayed_group(Duration::from_millis(500), 1), (3, 2, 1));
    // Control: the same interleaving without the delay takes an fsync more.
    assert_eq!(delayed_group(Duration::ZERO, 1), (3, 3, 0));
    // One other writer open, two required: no wait.
    assert_eq!(delayed_group(Duration::from_millis(500), 2), (3, 3, 0));
}

#[test]
fn a_lone_writer_never_waits_for_commit_delay() {
    let dir = TempDir::new("gc-lone");
    let opts = Options {
        commit_delay: Duration::from_secs(2),
        commit_siblings: 0,
        ..Options::default()
    };
    let db = Database::open(dir.path().join("t.db"), opts).unwrap();
    let before = db.stats().commit_delays; // opening commits the catalog
    let t = Instant::now();
    for k in ["a", "b", "c"] {
        put(&db, k).unwrap();
    }
    // siblings 0 means "wait even alone": every commit waited.
    assert_eq!(db.stats().commit_delays - before, 3);
    assert!(t.elapsed() >= Duration::from_secs(6));

    let dir = TempDir::new("gc-lone1");
    let opts = Options {
        commit_delay: Duration::from_secs(2),
        commit_siblings: 1,
        ..Options::default()
    };
    let db = Database::open(dir.path().join("t.db"), opts).unwrap();
    let t = Instant::now();
    for k in ["a", "b", "c"] {
        put(&db, k).unwrap();
    }
    assert_eq!(db.stats().commit_delays, 0, "no other writer was open");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // Nothing is left counted as open: the next lone commit does not wait.
    let t = Instant::now();
    let tx = db.begin_write().unwrap();
    drop(tx); // abandoned
    put(&db, "d").unwrap();
    assert!(t.elapsed() < Duration::from_secs(2));
    assert_eq!(db.stats().commit_delays, 0);
}
