//! A panic in one thread must not take the others down with it, and must not
//! leave the database answering from half-updated memory.
//! See docs/loopdb/14-panic-safety.md.
//!
//! Panics are injected from the fsync hook, so they fire at exact points:
//! inside the checkpoint's WAL reset (three locks held) or inside the
//! group-commit fsync (no lock held, but `syncing` is set).

mod common;

use common::TempDir;
use loopdb::fileio::trace;
use loopdb::sql::session::Session;
use loopdb::{BTree, Database, Error, Options, CATALOG_ROOT};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LONG: Duration = Duration::from_secs(20);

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

fn is_wal(path: &Path) -> bool {
    path.to_string_lossy().ends_with("-wal")
}

/// Panic in the fsync that resets the WAL at the end of a checkpoint. At
/// that moment the thread holds the `state` and `wal` mutexes and the
/// `wal_gen` lock, so all three are poisoned.
fn panic_in_wal_reset(dir: &Path) {
    let main_synced = Arc::new(AtomicBool::new(false));
    trace::set_sync_hook(
        dir,
        Arc::new(move |path| {
            if !is_wal(path) {
                main_synced.store(true, Ordering::SeqCst);
            } else if main_synced.load(Ordering::SeqCst) {
                panic!("injected panic in the WAL reset");
            }
            Ok(())
        }),
    );
}

#[test]
fn a_panic_while_holding_a_lock_breaks_the_database() {
    let dir = TempDir::new("panic-lock");
    let path = dir.path().join("p.db");
    let db = Database::open(&path, Options::default()).unwrap();
    put(&db, "a").unwrap();
    // A reader from before the panic, released after: its Drop must not
    // panic on the poisoned mutex.
    let old_reader = db.begin_read();

    panic_in_wal_reset(dir.path());
    let r = catch_unwind(AssertUnwindSafe(|| db.checkpoint()));
    trace::clear_sync_hook(dir.path());
    assert!(r.is_err(), "the injected panic did not fire");
    assert!(db.is_broken());

    // Before: every later call panicked on a PoisonError, forever, while
    // the process looked alive. Now writes get an error...
    assert!(matches!(put(&db, "b"), Err(Error::Broken)));
    // ...SQL gets PostgreSQL's "crash of another server process" code...
    let err = Session::new(db.clone()).query("SELECT 1").unwrap_err();
    assert_eq!(err.sqlstate(), "57P02");
    // ...and touching the poisoned state directly says what to do.
    let p = catch_unwind(AssertUnwindSafe(|| visible(&db, "a"))).unwrap_err();
    let msg = p.downcast_ref::<String>().expect("panic message");
    assert!(msg.contains("must be restarted"), "{msg}");

    drop(old_reader);

    // Reopening rebuilds memory from the files: the commit survived a
    // checkpoint that died halfway through resetting the WAL.
    drop(db);
    let db = Database::open(&path, Options::default()).unwrap();
    assert!(!db.is_broken());
    assert!(visible(&db, "a"));
    put(&db, "b").unwrap();
    assert!(visible(&db, "b"));
}

#[test]
fn a_panic_inside_a_transaction_only_rolls_it_back() {
    let dir = TempDir::new("panic-txn");
    let db = Database::open(dir.path().join("p.db"), Options::default()).unwrap();
    put(&db, "a").unwrap();

    let d = db.clone();
    let r = thread::spawn(move || {
        let _reader = d.begin_read();
        let mut tx = d.begin_write().unwrap();
        BTree::open(CATALOG_ROOT)
            .insert(&mut tx, b"never", b"v")
            .unwrap();
        panic!("a bug in the caller, holding a snapshot and the writer slot");
    })
    .join();
    assert!(r.is_err());

    // No shared state was half-changed: nothing to restart.
    assert!(!db.is_broken());
    assert_eq!(db.stats().active_readers, 0, "snapshot not released");
    let t = Instant::now();
    put(&db, "b").unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "writer slot not released"
    );
    assert!(!visible(&db, "never"));
    assert!(visible(&db, "b"));
    db.checkpoint().unwrap();
}

/// A checkpoint that panics after copying pages into the main file, before
/// its fsync, changed no shared state: `backfilled` has not moved, so the
/// next checkpoint copies the same frames again. No restart needed.
#[test]
fn a_panic_in_a_checkpoint_copy_is_not_fatal() {
    let dir = TempDir::new("panic-copy");
    let path = dir.path().join("p.db");
    let db = Database::open(&path, Options::default()).unwrap();
    for k in ["a", "b", "c"] {
        put(&db, k).unwrap();
    }
    let once = Arc::new(AtomicBool::new(false));
    let o = once.clone();
    trace::set_sync_hook(
        dir.path(),
        Arc::new(move |path| {
            if !is_wal(path) && !o.swap(true, Ordering::SeqCst) {
                panic!("injected panic in the checkpoint's main-file fsync");
            }
            Ok(())
        }),
    );
    let r = catch_unwind(AssertUnwindSafe(|| db.checkpoint()));
    assert!(r.is_err() && once.load(Ordering::SeqCst));
    assert!(!db.is_broken());
    put(&db, "d").unwrap();
    db.checkpoint().unwrap();
    trace::clear_sync_hook(dir.path());
    assert_eq!(db.stats().wal_frames, 0, "second checkpoint did not finish");
    drop(db);
    let db = Database::open(&path, Options::default()).unwrap();
    for k in ["a", "b", "c", "d"] {
        assert!(visible(&db, k), "{k} lost");
    }
}

/// The leader of a group commit panics inside its fsync. Without a guard,
/// `syncing` stays true and every follower sleeps forever.
#[test]
fn a_leader_that_panics_in_fsync_does_not_strand_its_followers() {
    let dir = TempDir::new("panic-leader");
    let db = Database::open(dir.path().join("p.db"), Options::default()).unwrap();
    put(&db, "a").unwrap();

    let (entered_tx, entered) = channel();
    let (go, go_rx) = channel::<()>();
    let chans = Mutex::new((entered_tx, go_rx));
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    trace::set_sync_hook(
        dir.path(),
        Arc::new(move |path| {
            if is_wal(path) && !f.swap(true, Ordering::SeqCst) {
                let c = chans.lock().unwrap();
                c.0.send(()).unwrap();
                let _ = c.1.recv_timeout(LONG);
                panic!("injected panic in the group-commit fsync");
            }
            Ok(())
        }),
    );

    let d = db.clone();
    let leader = thread::spawn(move || put(&d, "leader"));
    entered
        .recv_timeout(LONG)
        .expect("leader never reached fsync");

    // The follower appends while the leader's fsync "runs", then waits.
    let before = db.stats().last_frame;
    let (done_tx, done) = channel();
    let d = db.clone();
    thread::spawn(move || done_tx.send(put(&d, "follower")).unwrap());
    let t = Instant::now();
    while db.stats().last_frame == before {
        assert!(t.elapsed() < LONG, "follower never appended");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(50)); // let it reach the wait
                                              // A third transaction starts before the break and commits after it.
    let mut late = db.begin_write().unwrap();
    BTree::open(CATALOG_ROOT)
        .insert(&mut late, b"late", b"v")
        .unwrap();
    go.send(()).unwrap();

    assert!(leader.join().is_err(), "leader should have panicked");
    let follower = done.recv_timeout(LONG).expect("follower stranded forever");
    assert!(matches!(follower, Err(Error::Broken)), "{follower:?}");
    assert!(db.is_broken());

    // Refused BEFORE reaching the WAL: otherwise recovery would replay a
    // transaction whose client was told it failed.
    let frames = db.stats().last_frame;
    assert!(matches!(late.commit(), Err(Error::Broken)));
    assert_eq!(db.stats().last_frame, frames, "appended to a broken WAL");
    trace::clear_sync_hook(dir.path());
}
