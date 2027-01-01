//! Model-based test: run random operations against the B+tree and against
//! `std::collections::BTreeMap` and require identical results, across commits,
//! rollbacks, checkpoints, cache eviction and database restarts.

mod common;

use std::collections::BTreeMap;
use std::ops::Bound;

use common::{Rng, TempDir};
use loopdb::{BTree, Database, Options, PageRead};

fn small_opts() -> Options {
    Options {
        cache_pages: 16,             // force constant eviction
        checkpoint_after_frames: 64, // force frequent checkpoints and WAL resets
        ..Options::default()
    }
}

fn random_key(rng: &mut Rng) -> Vec<u8> {
    // Shared prefixes and varied lengths exercise ordering and separators.
    let n = rng.below(4000);
    let mut k = format!("key-{n:05}").into_bytes();
    if rng.chance(20) {
        let n = rng.below(60) as usize;
        k.extend(rng.bytes(n));
    }
    k
}

fn random_value(rng: &mut Rng) -> Vec<u8> {
    let len = if rng.chance(5) {
        1000 + rng.below(900)
    } else {
        rng.below(120)
    };
    rng.bytes(len as usize)
}

fn scan_all(tree: &BTree, tx: &impl PageRead) -> Vec<(Vec<u8>, Vec<u8>)> {
    tree.range(tx, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn random_operations_match_btreemap() {
    for seed in 1..=6u64 {
        let dir = TempDir::new("model");
        let path = dir.path().join("t.db");
        let mut rng = Rng::new(seed);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        let root = {
            let db = Database::open(&path, small_opts()).unwrap();
            let mut tx = db.begin_write().unwrap();
            let t = BTree::create(&mut tx).unwrap();
            tx.commit().unwrap();
            t.root()
        };
        let tree = BTree::open(root);

        for round in 0..25 {
            // Reopen every round: recovery and checkpoint-on-open run each time.
            let db = Database::open(&path, small_opts()).unwrap();
            let before = model.clone();
            let mut tx = db.begin_write().unwrap();
            for _ in 0..250 {
                let k = random_key(&mut rng);
                match rng.below(10) {
                    0..=5 => {
                        let v = random_value(&mut rng);
                        let got = tree.insert(&mut tx, &k, &v).unwrap();
                        assert_eq!(got, model.insert(k, v), "seed {seed} round {round}: insert");
                    }
                    6..=7 => {
                        let got = tree.delete(&mut tx, &k).unwrap();
                        assert_eq!(got, model.remove(&k), "seed {seed} round {round}: delete");
                    }
                    _ => {
                        let got = tree.get(&tx, &k).unwrap();
                        assert_eq!(
                            got.as_ref(),
                            model.get(&k),
                            "seed {seed} round {round}: get"
                        );
                    }
                }
            }

            if rng.chance(20) {
                tx.rollback().unwrap();
                model = before;
            } else {
                tx.commit().unwrap();
            }

            let r = db.begin_read();
            let all = scan_all(&tree, &r);
            let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(all.len(), expected.len(), "seed {seed} round {round}: size");
            assert!(
                all == expected,
                "seed {seed} round {round}: full scan differs"
            );

            // A bounded range query.
            let a = random_key(&mut rng);
            let b = random_key(&mut rng);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let got: Vec<_> = tree
                .range(&r, Bound::Included(&lo), Bound::Excluded(&hi))
                .unwrap()
                .map(|x| x.unwrap())
                .collect();
            let want: Vec<_> = model
                .range::<Vec<u8>, _>((Bound::Included(&lo), Bound::Excluded(&hi)))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert!(got == want, "seed {seed} round {round}: range differs");

            // `visit` (in place, docs/loopdb/22 §2): every kind of bound,
            // and stopping after `stop` entries.
            let bound = |rng: &mut Rng, k: &[u8]| match rng.below(3) {
                0 => Bound::Included(k.to_vec()),
                1 => Bound::Excluded(k.to_vec()),
                _ => Bound::Unbounded,
            };
            // Bounds on keys that exist half the time: that is where
            // inclusive and exclusive differ.
            let (lo, hi) = if model.len() >= 2 && rng.chance(50) {
                let i = rng.below(model.len() as u64) as usize;
                let j = rng.below(model.len() as u64) as usize;
                let (i, j) = (i.min(j), i.max(j));
                let key = |n: usize| model.keys().nth(n).unwrap().clone();
                (key(i), key(j))
            } else {
                (lo, hi)
            };
            let (lo_b, mut hi_b) = (bound(&mut rng, &lo), bound(&mut rng, &hi));
            if lo == hi && matches!(lo_b, Bound::Excluded(_)) {
                hi_b = Bound::Unbounded; // BTreeMap rejects (x, x) excluded
            }
            fn as_ref(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
                match b {
                    Bound::Included(k) => Bound::Included(k.as_slice()),
                    Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
                    Bound::Unbounded => Bound::Unbounded,
                }
            }
            let stop = rng.below(300) as usize;
            let mut got = Vec::new();
            tree.range(&r, as_ref(&lo_b), as_ref(&hi_b))
                .unwrap()
                .visit(&mut |k, v| {
                    got.push((k.to_vec(), v.to_vec()));
                    Ok(got.len() < stop)
                })
                .unwrap();
            let want: Vec<_> = model
                .range::<Vec<u8>, _>((lo_b.clone(), hi_b.clone()))
                .take(stop.max(1))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert!(got == want, "seed {seed} round {round}: visit differs");
        }
    }
}

#[test]
fn tree_stays_shallow() {
    let dir = TempDir::new("height");
    let db = Database::open(dir.path().join("h.db"), Options::default()).unwrap();
    let mut tx = db.begin_write().unwrap();
    let tree = BTree::create(&mut tx).unwrap();
    for i in 0..200_000u32 {
        tree.insert(
            &mut tx,
            &i.to_be_bytes(),
            b"row-payload-32-bytes-long......",
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let r = db.begin_read();
    let h = tree.height(&r).unwrap();
    assert!(h <= 3, "200k small keys should fit in 3 levels, got {h}");
    assert_eq!(
        tree.get(&r, &123_456u32.to_be_bytes())
            .unwrap()
            .unwrap()
            .len(),
        31
    );
}

#[test]
fn oversized_entry_is_rejected() {
    let dir = TempDir::new("big");
    let db = Database::open(dir.path().join("b.db"), Options::default()).unwrap();
    let mut tx = db.begin_write().unwrap();
    let tree = BTree::create(&mut tx).unwrap();
    let err = tree
        .insert(&mut tx, b"k", &vec![0u8; loopdb::MAX_CELL])
        .unwrap_err();
    assert!(matches!(err, loopdb::Error::TooLarge { .. }), "{err}");
}

/// `leaf_pages` (the page count ANALYZE stores for the cost model): a new
/// tree is one leaf, and one insert splits at most one leaf, so the count
/// starts at 1 and grows by 0 or 1 per insert, up to a multi-level tree.
#[test]
fn leaf_pages_counts_each_leaf_once() {
    let dir = TempDir::new("leaves");
    let db = Database::open(dir.path().join("t.db"), small_opts()).unwrap();
    let mut tx = db.begin_write().unwrap();
    let t = BTree::create(&mut tx).unwrap();
    assert_eq!(t.leaf_pages(&tx).unwrap(), 1);
    let mut rng = Rng::new(11);
    let mut leaves = 1;
    for i in 0..3000u32 {
        let key = format!("k{:08}", rng.below(1_000_000)).into_bytes();
        t.insert(&mut tx, &key, &[i as u8; 100]).unwrap();
        let now = t.leaf_pages(&tx).unwrap();
        assert!(
            now == leaves || now == leaves + 1,
            "{leaves} -> {now} at insert {i}"
        );
        leaves = now;
    }
    assert!(t.height(&tx).unwrap() >= 2, "too few rows for splits");
    assert!(leaves > 20, "{leaves} leaves");
    tx.commit().unwrap();
}
