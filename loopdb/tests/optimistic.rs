//! Optimistic transactions (`Session::set_optimistic`): writes without the
//! writer slot, validated at COMMIT by replay. Two sessions in one thread
//! give every interleaving exactly; the last test races threads.
//! See docs/loopdb/26-optimistic-transactions.md.

mod common;

use std::time::{Duration, Instant};

use common::TempDir;
use loopdb::sql::{Session, Value};
use loopdb::{Database, Error, Options};

fn open(dir: &TempDir) -> Database {
    let opts = Options {
        writer_wait: Duration::from_millis(200),
        ..Options::default()
    };
    Database::open(dir.path().join("o.db"), opts).unwrap()
}

fn session(db: &Database, optimistic: bool) -> Session {
    let mut s = Session::new(db.clone());
    s.set_optimistic(optimistic);
    s
}

fn ok(s: &mut Session, sql: &str) {
    s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn code(s: &mut Session, sql: &str) -> &'static str {
    match s.query(sql) {
        Err(Error::Sql { code, .. }) => code,
        other => panic!("{sql}: expected an SQL error, got {other:?}"),
    }
}

fn int(s: &mut Session, sql: &str) -> i64 {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    match r.last().unwrap().rows[0][0] {
        Value::Int(v) => v,
        ref v => panic!("{sql}: {v:?}"),
    }
}

fn setup(db: &Database) {
    let mut s = session(db, false);
    ok(
        &mut s,
        "CREATE TABLE acct (id BIGINT PRIMARY KEY, bal BIGINT)",
    );
    ok(&mut s, "CREATE TABLE other (id BIGINT PRIMARY KEY)");
    ok(&mut s, "INSERT INTO acct VALUES (1, 100), (2, 100)");
}

#[test]
fn a_transaction_nobody_raced_commits_its_own_pages() {
    let dir = TempDir::new("opt-alone");
    let db = open(&dir);
    setup(&db);
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE acct SET bal = bal + 1 WHERE id = 1");
    // No writer slot is held while the transaction is open.
    assert!(!a.holds_writer());
    ok(&mut a, "COMMIT");
    let st = db.stats();
    assert_eq!(
        (
            st.optimistic_unchanged,
            st.optimistic_replayed,
            st.optimistic_conflicts
        ),
        (1, 0, 0)
    );
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 101);
}

#[test]
fn writers_no_longer_wait_for_each_other() {
    let dir = TempDir::new("opt-nowait");
    let db = open(&dir);
    setup(&db);
    // With the single writer, the second transaction's first write waits for
    // the slot, here until writer_wait (200 ms) gives up.
    let (mut a, mut b) = (session(&db, false), session(&db, false));
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (1)");
    ok(&mut b, "BEGIN");
    let t = Instant::now();
    assert!(matches!(
        b.query("INSERT INTO other VALUES (2)"),
        Err(Error::Busy)
    ));
    assert!(t.elapsed() >= Duration::from_millis(200));
    ok(&mut a, "ROLLBACK");
    ok(&mut b, "ROLLBACK");

    // Optimistic: both write at once; the second COMMIT replays its insert on
    // top of the first and gets the same answer ("INSERT 0 1").
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (1)");
    ok(&mut b, "BEGIN");
    ok(&mut b, "INSERT INTO other VALUES (2)");
    ok(&mut a, "COMMIT");
    ok(&mut b, "COMMIT");
    let st = db.stats();
    assert_eq!(
        (
            st.optimistic_unchanged,
            st.optimistic_replayed,
            st.optimistic_conflicts
        ),
        (1, 1, 0)
    );
    assert_eq!(int(&mut a, "SELECT count(*) FROM other"), 2);
}

#[test]
fn a_blind_increment_is_replayed_not_lost() {
    let dir = TempDir::new("opt-incr");
    let db = open(&dir);
    setup(&db);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE acct SET bal = bal + 10 WHERE id = 1");
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE acct SET bal = bal + 20 WHERE id = 1");
    ok(&mut a, "COMMIT");
    // b's pages say 120; committing them would lose a's +10. The replay
    // computes bal + 20 on 110; the client saw only "UPDATE 1" either way.
    ok(&mut b, "COMMIT");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 130);
}

#[test]
fn a_changed_read_is_a_conflict() {
    let dir = TempDir::new("opt-lost");
    let db = open(&dir);
    setup(&db);
    // Read-modify-write computed by the client: the classic lost update.
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 100);
    ok(&mut a, "UPDATE acct SET bal = 110 WHERE id = 1");
    ok(&mut b, "BEGIN");
    assert_eq!(int(&mut b, "SELECT bal FROM acct WHERE id = 1"), 100);
    ok(&mut b, "UPDATE acct SET bal = 120 WHERE id = 1");
    ok(&mut a, "COMMIT");
    // Replayed, b's SELECT now says 110, not the 100 its client acted on.
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(b.status(), b'I'); // the transaction is over
    assert_eq!(db.stats().optimistic_conflicts, 1);
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 110);
}

#[test]
fn a_commit_between_the_read_and_the_write_is_caught() {
    let dir = TempDir::new("opt-between");
    let db = open(&dir);
    setup(&db);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut b, "BEGIN");
    assert_eq!(int(&mut b, "SELECT bal FROM acct WHERE id = 1"), 100);
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE acct SET bal = 110 WHERE id = 1");
    ok(&mut a, "COMMIT");
    // b's write must build on the snapshot of its read. On the latest one,
    // nobody would have committed since, and COMMIT would take b's pages
    // without replaying the read that said 100.
    ok(&mut b, "UPDATE acct SET bal = 120 WHERE id = 1");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 110);
}

#[test]
fn a_read_of_untouched_data_survives_a_concurrent_commit() {
    let dir = TempDir::new("opt-untouched");
    let db = open(&dir);
    setup(&db);
    let mut w = session(&db, false);
    // Single writer: the upgrade from read to write fails as soon as anyone
    // committed since the snapshot, whatever they changed.
    let mut a = session(&db, false);
    ok(&mut a, "BEGIN");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 2"), 100);
    ok(&mut w, "INSERT INTO other VALUES (7)");
    assert_eq!(
        code(&mut a, "UPDATE acct SET bal = 90 WHERE id = 2"),
        "40001"
    );
    ok(&mut a, "ROLLBACK");

    // Optimistic: the commit touched only `other`'s pages, none that this
    // transaction read or wrote, so its pages are taken without a replay.
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 2"), 100);
    ok(&mut w, "INSERT INTO other VALUES (8)");
    ok(&mut a, "UPDATE acct SET bal = 90 WHERE id = 2");
    ok(&mut a, "COMMIT");
    let st = db.stats();
    assert_eq!((st.optimistic_validated, st.optimistic_replayed), (1, 0));
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 2"), 90);
}

#[test]
fn a_duplicate_key_found_at_replay_is_a_conflict() {
    let dir = TempDir::new("opt-dup");
    let db = open(&dir);
    setup(&db);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (5)");
    ok(&mut b, "BEGIN");
    ok(&mut b, "INSERT INTO other VALUES (5)"); // fine on b's snapshot
    ok(&mut a, "COMMIT");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(int(&mut a, "SELECT count(*) FROM other"), 1);
    // A duplicate the transaction can already see fails at once, as before.
    ok(&mut b, "BEGIN");
    assert_eq!(code(&mut b, "INSERT INTO other VALUES (5)"), "23505");
    assert_eq!(b.status(), b'E');
    ok(&mut b, "COMMIT"); // rolls back
}

#[test]
fn rollback_and_abandon_leave_nothing_behind() {
    let dir = TempDir::new("opt-rollback");
    let db = open(&dir);
    setup(&db);
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (1)");
    ok(&mut a, "ROLLBACK");
    {
        let mut b = session(&db, true);
        ok(&mut b, "BEGIN");
        ok(&mut b, "INSERT INTO other VALUES (2)");
    } // the connection died
    assert_eq!(db.stats().active_readers, 0);
    assert_eq!(int(&mut a, "SELECT count(*) FROM other"), 0);
    // And the writer slot is free: a single-writer transaction gets it now.
    let mut w = session(&db, false);
    ok(&mut w, "INSERT INTO other VALUES (3)");
}

#[test]
fn the_mode_is_fixed_when_the_transaction_begins() {
    let dir = TempDir::new("opt-latch");
    let db = open(&dir);
    setup(&db);
    let mut a = session(&db, false);
    ok(&mut a, "BEGIN");
    assert_eq!(int(&mut a, "SELECT bal FROM acct WHERE id = 1"), 100);
    // Turned on mid-transaction: the read above was not logged, so this
    // transaction must stay a single-writer one.
    a.set_optimistic(true);
    ok(&mut a, "UPDATE acct SET bal = 1 WHERE id = 1");
    assert!(a.holds_writer());
    ok(&mut a, "COMMIT");
    assert_eq!(db.stats().optimistic_unchanged, 0);
}

#[test]
fn racing_read_modify_write_transactions_are_serializable() {
    let dir = TempDir::new("opt-race");
    let db = open(&dir);
    setup(&db);
    const THREADS: i64 = 8;
    const EACH: i64 = 25;
    let retries: u64 = std::thread::scope(|s| {
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let db = db.clone();
                s.spawn(move || {
                    let mut c = session(&db, true);
                    let mut retries = 0;
                    for _ in 0..EACH {
                        loop {
                            ok(&mut c, "BEGIN");
                            // The client computes the new value from what it read.
                            let bal = int(&mut c, "SELECT bal FROM acct WHERE id = 1");
                            ok(
                                &mut c,
                                &format!("UPDATE acct SET bal = {} WHERE id = 1", bal + 1),
                            );
                            match c.query("COMMIT") {
                                Ok(_) => break,
                                Err(Error::Sql { code: "40001", .. }) => retries += 1,
                                Err(e) => panic!("{e}"),
                            }
                        }
                    }
                    retries
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).sum()
    });
    let mut c = session(&db, false);
    // No increment lost: every commit saw the one before it.
    assert_eq!(
        int(&mut c, "SELECT bal FROM acct WHERE id = 1"),
        100 + THREADS * EACH
    );
    let st = db.stats();
    assert_eq!(st.optimistic_conflicts, retries);
    assert_eq!(
        st.optimistic_unchanged + st.optimistic_replayed,
        (THREADS * EACH) as u64
    );
}

fn open_checkpointing(dir: &TempDir) -> Database {
    let opts = Options {
        checkpoint_after_frames: 4,
        ..Options::default()
    };
    Database::open(dir.path().join("o.db"), opts).unwrap()
}

#[test]
fn an_open_optimistic_transaction_does_not_hold_the_wal_back() {
    let dir = TempDir::new("opt-expire");
    let db = open_checkpointing(&dir);
    setup(&db);
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (100)");
    let resets = db.stats().wal_resets;
    let mut w = session(&db, false);
    for i in 0..20 {
        ok(&mut w, &format!("INSERT INTO other VALUES ({i})"));
    }
    // A reader on an old snapshot would keep every frame (see snapshots.rs);
    // the speculative one was expired instead, and the WAL was reset.
    let st = db.stats();
    assert!(st.speculative_expiries > 0);
    assert!(st.wal_resets > resets, "{st:?}");
    // It needs no snapshot to commit: the replay runs on the latest state.
    ok(&mut a, "COMMIT");
    assert_eq!(db.stats().optimistic_replayed, 1);
    assert_eq!(int(&mut w, "SELECT count(*) FROM other"), 21);
}

#[test]
fn reading_on_an_expired_snapshot_is_a_conflict() {
    let dir = TempDir::new("opt-expired-read");
    let db = open_checkpointing(&dir);
    setup(&db);
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (100)");
    let mut w = session(&db, false);
    for i in 0..20 {
        ok(&mut w, &format!("INSERT INTO other VALUES ({i})"));
    }
    assert!(db.stats().speculative_expiries > 0);
    // Its old pages may have been overwritten in the main file: no answer
    // from them.
    assert_eq!(code(&mut a, "SELECT count(*) FROM other"), "40001");
    assert_eq!(a.status(), b'E');
    ok(&mut a, "COMMIT"); // rolls back
    assert_eq!(int(&mut w, "SELECT count(*) FROM other"), 20);
}

#[test]
fn an_ordinary_reader_still_holds_the_wal_back() {
    let dir = TempDir::new("opt-reader");
    let db = open_checkpointing(&dir);
    setup(&db);
    let mut r = session(&db, true);
    ok(&mut r, "BEGIN");
    assert_eq!(int(&mut r, "SELECT count(*) FROM other"), 0);
    let mut w = session(&db, false);
    let resets = db.stats().wal_resets;
    for i in 0..20 {
        ok(&mut w, &format!("INSERT INTO other VALUES ({i})"));
    }
    assert_eq!(db.stats().wal_resets, resets);
    // Still its snapshot, still consistent.
    assert_eq!(int(&mut r, "SELECT count(*) FROM other"), 0);
    ok(&mut r, "COMMIT");
}

/// A table of `n` rows with 80-byte fillers: about 40 rows per leaf.
fn big_table(db: &Database, name: &str, n: i64) {
    let mut s = session(db, false);
    ok(
        &mut s,
        &format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, v BIGINT, f TEXT)"),
    );
    for k in (0..n).step_by(100) {
        let rows: Vec<String> = (k..(k + 100).min(n))
            .map(|i| format!("({i}, 0, '{}')", "x".repeat(80)))
            .collect();
        ok(
            &mut s,
            &format!("INSERT INTO {name} VALUES {}", rows.join(", ")),
        );
    }
}

fn stats(db: &Database) -> (u64, u64, u64, u64) {
    let st = db.stats();
    (
        st.optimistic_unchanged,
        st.optimistic_validated,
        st.optimistic_replayed,
        st.optimistic_conflicts,
    )
}

#[test]
fn writers_on_different_leaves_commit_without_a_replay() {
    let dir = TempDir::new("opt-disjoint");
    let db = open(&dir);
    big_table(&db, "big", 2000);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE big SET v = v + 1 WHERE id = 5");
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE big SET v = v + 2 WHERE id = 1905");
    ok(&mut a, "COMMIT");
    ok(&mut b, "COMMIT");
    assert_eq!(stats(&db), (1, 1, 0, 0));
    let r = a.query("SHOW loopdb_optimistic").unwrap();
    assert_eq!(
        r[0].rows[0][0],
        Value::Text("unchanged=1 validated=1 replayed=0 conflicts=0 expiries=0".into())
    );
    assert_eq!(int(&mut a, "SELECT v FROM big WHERE id = 5"), 1);
    assert_eq!(int(&mut a, "SELECT v FROM big WHERE id = 1905"), 2);
}

#[test]
fn a_changed_read_page_sends_the_transaction_to_the_replay() {
    let dir = TempDir::new("opt-readpage");
    let db = open(&dir);
    big_table(&db, "big", 2000);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    // b reads row 5, writes row 1905 (another leaf).
    ok(&mut b, "BEGIN");
    assert_eq!(int(&mut b, "SELECT v FROM big WHERE id = 5"), 0);
    ok(&mut b, "UPDATE big SET v = 9 WHERE id = 1905");
    // a changes row 6: the leaf b read, not the row.
    ok(&mut a, "UPDATE big SET v = 1 WHERE id = 6");
    // The page changed, so b cannot be taken as it is; the replay reads
    // row 5 again, still 0, and commits.
    ok(&mut b, "COMMIT");
    assert_eq!(stats(&db).2, 1);
    // Now the row b reads itself changes: the replay sees it, 40001.
    ok(&mut b, "BEGIN");
    assert_eq!(int(&mut b, "SELECT v FROM big WHERE id = 5"), 0);
    ok(&mut b, "UPDATE big SET v = 10 WHERE id = 1905");
    ok(&mut a, "UPDATE big SET v = 1 WHERE id = 5");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(int(&mut a, "SELECT v FROM big WHERE id = 1905"), 9);
}

#[test]
fn write_skew_is_refused() {
    // Two doctors on call; each may leave if the other stays. Under
    // snapshot isolation both leave (each saw two on call). Serializable
    // must refuse one.
    let dir = TempDir::new("opt-skew");
    let db = open(&dir);
    let mut s = session(&db, false);
    ok(
        &mut s,
        "CREATE TABLE oncall (id BIGINT PRIMARY KEY, here BIGINT)",
    );
    ok(&mut s, "INSERT INTO oncall VALUES (1, 1), (2, 1)");
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    for (c, id) in [(&mut a, 1), (&mut b, 2)] {
        ok(c, "BEGIN");
        assert_eq!(int(c, "SELECT count(*) FROM oncall WHERE here = 1"), 2);
        ok(c, &format!("UPDATE oncall SET here = 0 WHERE id = {id}"));
    }
    ok(&mut a, "COMMIT");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(int(&mut s, "SELECT count(*) FROM oncall WHERE here = 1"), 1);
}

#[test]
fn pages_allocated_by_both_go_to_the_replay() {
    let dir = TempDir::new("opt-alloc");
    let db = open(&dir);
    big_table(&db, "t1", 10);
    big_table(&db, "t2", 10);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    let many = |t: &str, from: i64| {
        let rows: Vec<String> = (from..from + 200)
            .map(|i| format!("({i}, 0, '{}')", "y".repeat(80)))
            .collect();
        format!("INSERT INTO {t} VALUES {}", rows.join(", "))
    };
    // Each splits its own tree, numbering new pages from the same size.
    ok(&mut a, "BEGIN");
    ok(&mut a, &many("t1", 100));
    ok(&mut b, "BEGIN");
    ok(&mut b, &many("t2", 100));
    ok(&mut a, "COMMIT");
    ok(&mut b, "COMMIT");
    assert_eq!(stats(&db), (1, 0, 1, 0));
    assert_eq!(int(&mut a, "SELECT count(*) FROM t1"), 210);
    assert_eq!(int(&mut a, "SELECT count(*) FROM t2"), 210);
}

#[test]
fn a_validated_commit_keeps_the_latest_database_size() {
    let dir = TempDir::new("opt-size");
    let db = open(&dir);
    big_table(&db, "t1", 10);
    big_table(&db, "t2", 10);
    let (mut a, mut b) = (session(&db, true), session(&db, true));
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE t2 SET v = 1 WHERE id = 3"); // allocates nothing
                                                    // a grows the database.
    let rows: Vec<String> = (100..300)
        .map(|i| format!("({i}, 0, '{}')", "y".repeat(80)))
        .collect();
    ok(
        &mut a,
        &format!("INSERT INTO t1 VALUES {}", rows.join(", ")),
    );
    let size = db.stats().db_size_pages;
    ok(&mut b, "COMMIT");
    assert_eq!(stats(&db).1, 1);
    // Taking b's snapshot size would hand a's pages out again.
    assert_eq!(db.stats().db_size_pages, size);
    let rows: Vec<String> = (100..300)
        .map(|i| format!("({i}, 0, '{}')", "z".repeat(80)))
        .collect();
    ok(
        &mut b,
        &format!("INSERT INTO t2 VALUES {}", rows.join(", ")),
    );
    assert_eq!(int(&mut a, "SELECT count(*) FROM t1"), 210);
    assert_eq!(int(&mut a, "SELECT count(*) FROM t2"), 210);
    assert_eq!(int(&mut a, "SELECT v FROM t2 WHERE id = 3"), 1);
}

#[test]
fn a_wal_reset_since_the_snapshot_sends_the_transaction_to_the_replay() {
    let dir = TempDir::new("opt-reset");
    let db = open_checkpointing(&dir);
    setup(&db);
    let mut a = session(&db, true);
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO other VALUES (100)");
    let mut w = session(&db, false);
    ok(&mut w, "INSERT INTO other VALUES (1)"); // the page a wrote
    let resets = db.stats().wal_resets;
    // Enough commits elsewhere for checkpoints to reset the WAL: the frame
    // that changed `other` is no longer indexed, as if nothing had.
    for i in 10..40 {
        ok(&mut w, &format!("INSERT INTO acct VALUES ({i}, 0)"));
    }
    assert!(db.stats().wal_resets > resets);
    ok(&mut a, "COMMIT");
    // Taking a's page as it was would drop row 1.
    assert_eq!(stats(&db).2, 1);
    assert_eq!(int(&mut w, "SELECT count(*) FROM other"), 2);
}

/// The pages of a kept transaction are sealed and their frame checksums
/// begun before the writer slot is taken (`seal_pages`); a crash right
/// after COMMIT must find every frame whole. The files are copied while the
/// database is open, as a crash would leave them: nothing checkpointed.
#[test]
fn frames_checksummed_outside_the_slot_are_recovered() {
    let dir = TempDir::new("opt-recover");
    let db = open(&dir);
    big_table(&db, "big", 2000);
    let (mut a, mut b, mut c) = (session(&db, true), session(&db, true), session(&db, true));
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE big SET v = v + 1 WHERE id = 5");
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE big SET v = v + 2 WHERE id = 1905");
    ok(&mut c, "BEGIN");
    ok(&mut c, "UPDATE big SET v = v + 3 WHERE id = 5");
    ok(&mut a, "COMMIT"); // unchanged: its own pages
    ok(&mut b, "COMMIT"); // validated: its own pages
    ok(&mut c, "COMMIT"); // replayed: sealed in the slot
    assert_eq!(stats(&db), (1, 1, 1, 0));

    let copy = TempDir::new("opt-recover-copy");
    let (src, dst) = (dir.path().join("o.db"), copy.path().join("o.db"));
    std::fs::copy(&src, &dst).unwrap();
    std::fs::copy(loopdb::wal_path_for(&src), loopdb::wal_path_for(&dst)).unwrap();
    drop((a, b, c));
    let db2 = open(&copy);
    let mut s = session(&db2, false);
    assert_eq!(int(&mut s, "SELECT v FROM big WHERE id = 5"), 4);
    assert_eq!(int(&mut s, "SELECT v FROM big WHERE id = 1905"), 2);
    assert_eq!(int(&mut s, "SELECT sum(v) FROM big"), 6);
    assert_eq!(int(&mut s, "SELECT count(*) FROM big"), 2000);
    drop(db);
}
