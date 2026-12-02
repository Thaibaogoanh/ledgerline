//! Snapshot isolation and the single-writer rule.

mod common;

use std::time::Duration;

use common::TempDir;
use loopdb::{BTree, Database, Error, Options};

fn setup(tag: &str) -> (TempDir, Database, BTree) {
    let dir = TempDir::new(tag);
    let db = Database::open(
        dir.path().join("s.db"),
        Options {
            writer_wait: Duration::from_millis(200),
            ..Options::default()
        },
    )
    .unwrap();
    let mut tx = db.begin_write().unwrap();
    let tree = BTree::create(&mut tx).unwrap();
    tree.insert(&mut tx, b"balance", b"100").unwrap();
    tx.commit().unwrap();
    (dir, db, tree)
}

#[test]
fn reader_keeps_its_snapshot_while_a_writer_commits() {
    let (_dir, db, tree) = setup("iso");
    let old_reader = db.begin_read();

    let mut w = db.begin_write().unwrap();
    tree.insert(&mut w, b"balance", b"40").unwrap();
    // Uncommitted change is invisible to readers.
    assert_eq!(tree.get(&old_reader, b"balance").unwrap().unwrap(), b"100");
    assert_eq!(
        tree.get(&db.begin_read(), b"balance").unwrap().unwrap(),
        b"100"
    );
    w.commit().unwrap();

    // Old snapshot still sees the old value; a new snapshot sees the new one.
    assert_eq!(tree.get(&old_reader, b"balance").unwrap().unwrap(), b"100");
    assert_eq!(
        tree.get(&db.begin_read(), b"balance").unwrap().unwrap(),
        b"40"
    );
}

#[test]
fn old_reader_survives_checkpoint() {
    let (_dir, db, tree) = setup("ckpt");
    let old_reader = db.begin_read();
    for i in 0..50 {
        let mut w = db.begin_write().unwrap();
        tree.insert(&mut w, b"balance", format!("{i}").as_bytes())
            .unwrap();
        w.commit().unwrap();
    }
    db.checkpoint().unwrap();
    // The WAL cannot be reset while the old reader still needs its frames.
    assert!(db.stats().wal_frames > 0);
    assert_eq!(tree.get(&old_reader, b"balance").unwrap().unwrap(), b"100");

    drop(old_reader);
    db.checkpoint().unwrap();
    assert_eq!(
        db.stats().wal_frames,
        0,
        "WAL is reset once no reader needs it"
    );
    assert_eq!(
        tree.get(&db.begin_read(), b"balance").unwrap().unwrap(),
        b"49"
    );
}

#[test]
fn rollback_discards_changes() {
    let (_dir, db, tree) = setup("rollback");
    let mut w = db.begin_write().unwrap();
    tree.insert(&mut w, b"balance", b"0").unwrap();
    tree.insert(&mut w, b"other", b"x").unwrap();
    drop(w); // rollback
    let r = db.begin_read();
    assert_eq!(tree.get(&r, b"balance").unwrap().unwrap(), b"100");
    assert_eq!(tree.get(&r, b"other").unwrap(), None);
}

#[test]
fn second_writer_waits_then_times_out() {
    let (_dir, db, _tree) = setup("busy");
    let _w1 = db.begin_write().unwrap();
    let err = db.begin_write().map(|_| ()).unwrap_err();
    assert!(matches!(err, Error::Busy), "{err}");
}

#[test]
fn readers_run_in_parallel_with_a_writer() {
    let (_dir, db, tree) = setup("parallel");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let db = db.clone();
        let stop = stop.clone();
        readers.push(std::thread::spawn(move || {
            let mut reads = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let r = db.begin_read();
                // Each snapshot must see a consistent pair: a == b.
                let a = tree.get(&r, b"a").unwrap();
                let b = tree.get(&r, b"b").unwrap();
                assert_eq!(a, b, "torn read across two keys of one transaction");
                reads += 1;
            }
            reads
        }));
    }
    for i in 0..300u32 {
        let mut w = db.begin_write().unwrap();
        let v = i.to_be_bytes();
        tree.insert(&mut w, b"a", &v).unwrap();
        tree.insert(&mut w, b"b", &v).unwrap();
        w.commit().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let total: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(total > 0);
}
