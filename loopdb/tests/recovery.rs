//! Crash recovery: cut or corrupt the WAL at arbitrary points and check that
//! the database reopens exactly at the last fully committed transaction.

mod common;

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;

use common::{Rng, TempDir};
use loopdb::{wal_path_for, BTree, Database, Options};

fn no_auto_checkpoint() -> Options {
    Options {
        checkpoint_after_frames: u64::MAX,
        ..Options::default()
    }
}

fn contents(db: &Database, tree: BTree) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let r = db.begin_read();
    tree.range(&r, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|x| x.unwrap())
        .collect()
}

/// Build a database whose whole history is still in the WAL, recording the
/// WAL length and the expected contents after every commit.
fn build_history(dir: &Path) -> (BTree, Vec<(u64, BTreeMap<Vec<u8>, Vec<u8>>)>) {
    let path = dir.join("r.db");
    let wal = wal_path_for(&path);
    let db = Database::open(&path, no_auto_checkpoint()).unwrap();
    let mut tx = db.begin_write().unwrap();
    let tree = BTree::create(&mut tx).unwrap();
    tx.commit().unwrap();

    let mut rng = Rng::new(7);
    let mut model = BTreeMap::new();
    let mut history = vec![(std::fs::metadata(&wal).unwrap().len(), model.clone())];
    for t in 0..40u32 {
        let mut tx = db.begin_write().unwrap();
        for j in 0..(1 + rng.below(40)) {
            let k = format!("t{t:03}-{j:03}").into_bytes();
            let n = rng.below(300) as usize;
            let v = rng.bytes(n);
            tree.insert(&mut tx, &k, &v).unwrap();
            model.insert(k, v);
        }
        tx.commit().unwrap();
        history.push((std::fs::metadata(&wal).unwrap().len(), model.clone()));
    }
    drop(db);
    (tree, history)
}

fn copy_db(from: &Path, to: &Path, wal_len: Option<u64>, flip_at: Option<u64>) {
    std::fs::copy(from.join("r.db"), to.join("r.db")).unwrap();
    let mut wal = std::fs::read(wal_path_for(&from.join("r.db"))).unwrap();
    if let Some(n) = wal_len {
        wal.truncate(n as usize);
    }
    if let Some(i) = flip_at {
        wal[i as usize] ^= 0x40;
    }
    std::fs::write(wal_path_for(&to.join("r.db")), wal).unwrap();
}

#[test]
fn torn_wal_recovers_last_full_commit() {
    let src = TempDir::new("hist");
    let (tree, history) = build_history(src.path());
    let full_len = history.last().unwrap().0;
    let base_len = history[0].0;

    let mut rng = Rng::new(99);
    for _ in 0..60 {
        let cut = base_len + rng.below(full_len - base_len + 1);
        let dst = TempDir::new("cut");
        copy_db(src.path(), dst.path(), Some(cut), None);

        let db = Database::open(dst.path().join("r.db"), Options::default()).unwrap();
        let expected = &history.iter().rev().find(|(len, _)| *len <= cut).unwrap().1;
        let got = contents(&db, tree);
        assert!(
            &got == expected,
            "cut at {cut}: got {} keys, expected {}",
            got.len(),
            expected.len()
        );
    }
}

#[test]
fn corrupted_frame_drops_that_commit_and_everything_after() {
    let src = TempDir::new("hist2");
    let (tree, history) = build_history(src.path());

    // Flip a byte inside the 20th transaction's frames.
    let (start, _) = history[19];
    let (end, _) = history[20];
    let flip = start + (end - start) / 2;
    let dst = TempDir::new("flip");
    copy_db(src.path(), dst.path(), None, Some(flip));

    let db = Database::open(dst.path().join("r.db"), Options::default()).unwrap();
    assert!(db.stats().wal_bytes_discarded_at_open > 0);
    assert!(
        contents(&db, tree) == history[19].1,
        "state must be the 19th commit"
    );
}

#[test]
fn reopen_after_clean_checkpoint_keeps_everything() {
    let src = TempDir::new("clean");
    let (tree, history) = build_history(src.path());
    let path = src.path().join("r.db");
    {
        let db = Database::open(&path, Options::default()).unwrap(); // checkpoints on open
        assert_eq!(db.stats().wal_frames, 0);
    }
    let db = Database::open(&path, Options::default()).unwrap();
    assert!(contents(&db, tree) == history.last().unwrap().1);
}

/// A WAL reset keeps the file (docs/loopdb/03 §5.1): after the first reset,
/// no truncate of the WAL, and no frame written past the size the first
/// generation reached: every later frame overwrites blocks the file has.
#[test]
fn wal_resets_overwrite_the_file_instead_of_growing_it() {
    use loopdb::fileio::trace::{self, Op};
    let dir = TempDir::new("walkeep");
    let opts = Options {
        checkpoint_after_frames: 8,
        ..Options::default()
    };
    trace::start(dir.path());
    let db = Database::open(dir.path().join("k.db"), opts).unwrap();
    let tree = BTree::open(loopdb::CATALOG_ROOT);
    for i in 0..200u32 {
        let mut tx = db.begin_write().unwrap();
        tree.insert(&mut tx, format!("k{i:05}").as_bytes(), &[b'x'; 100])
            .unwrap();
        tx.commit().unwrap();
    }
    let resets = db.stats().wal_resets;
    drop(db);
    let ops = trace::stop();
    let wal = wal_path_for(&dir.path().join("k.db"));
    assert!(resets >= 5, "only {resets} WAL resets");

    // Header writes: the first creates the file, each later one is a reset.
    let headers: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| matches!(o, Op::Write { path, offset: 0, .. } if *path == wal))
        .map(|(i, _)| i)
        .collect();
    assert!(
        headers.len() as u64 > resets,
        "{} header writes",
        headers.len()
    );
    let end = |o: &Op| match o {
        Op::Write { path, offset, data } if *path == wal => offset + data.len() as u64,
        _ => 0,
    };
    let first_reset = headers[1];
    let high_water = ops[..first_reset].iter().map(end).max().unwrap();
    for o in &ops[first_reset..] {
        assert!(
            !matches!(o, Op::SetLen { path, .. } if *path == wal),
            "the WAL was truncated after the first reset"
        );
        assert!(
            end(o) <= high_water,
            "the WAL grew past its first generation"
        );
    }
}
