//! `ANALYZE` and the row estimates of `EXPLAIN` (src/sql/stats.rs,
//! docs/loopdb/16-statistics.md).
//!
//! The main test measures the *q-error* of the estimates, max(est/actual,
//! actual/est): 1 is perfect, 2 means off by a factor of two either way.
//! It is the usual measure in the literature (Moerkotte, Neumann, Steidl,
//! "Preventing bad plans by bounding the impact of cardinality estimation
//! errors", VLDB 2009) because a plan's cost grows with the factor, not the
//! difference.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::{Identity, Session};
use loopdb::{Database, Options};

fn open(dir: &TempDir) -> Database {
    Database::open(dir.path().join("s.db"), Options::default()).unwrap()
}

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

#[track_caller]
fn fails(s: &mut Session, sql: &str, sqlstate: &str) {
    match s.query(sql) {
        Ok(r) => panic!("{sql} should fail, got {r:?}"),
        Err(e) => assert_eq!(e.sqlstate(), sqlstate, "{sql}: {e}"),
    }
}

fn count(s: &mut Session, sql: &str) -> f64 {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.last().unwrap().rows[0][0]
        .to_pg_text()
        .unwrap()
        .parse()
        .unwrap()
}

fn explain(s: &mut Session, sql: &str) -> Vec<String> {
    let r = s
        .query(&format!("EXPLAIN {sql}"))
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.last()
        .unwrap()
        .rows
        .iter()
        .map(|row| row[0].to_pg_text().unwrap())
        .collect()
}

/// The `rows=N` of the first plan line containing `node`.
#[track_caller]
fn estimate(s: &mut Session, sql: &str, node: &str) -> f64 {
    let plan = explain(s, sql);
    let line = plan
        .iter()
        .find(|l| l.contains(node))
        .unwrap_or_else(|| panic!("no {node} in {plan:#?}"));
    // `... (cost=S..T rows=N)`
    let at = line
        .rfind(" rows=")
        .unwrap_or_else(|| panic!("no estimate: {line}"));
    line[at + 6..line.len() - 1].parse().unwrap()
}

fn q_error(est: f64, actual: f64) -> f64 {
    let (e, a) = (est.max(1.0), actual.max(1.0));
    (e / a).max(a / e)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// `t`: 20 000 rows, built to be hard for defaults:
/// - `cat`: 40% are 0, the rest uniform over 1..=1000 (skew → MCV);
/// - `score`: sum of three uniform 0..999 (a hump, not flat → histogram);
/// - `tag`: 50 values, 10% NULL.
fn skewed(s: &mut Session, rows: usize) {
    ok(
        s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, cat BIGINT, score BIGINT, tag TEXT)",
    );
    let mut rng = Rng::new(16);
    let mut values = Vec::new();
    for i in 0..rows {
        let cat = if rng.below(100) < 40 {
            0
        } else {
            1 + rng.below(1000)
        };
        let score = rng.below(1000) + rng.below(1000) + rng.below(1000);
        let tag = if rng.below(10) == 0 {
            "NULL".to_string()
        } else {
            format!("'k{:02}'", rng.below(50))
        };
        values.push(format!("({i}, {cat}, {score}, {tag})"));
        if values.len() == 1000 {
            ok(s, &format!("INSERT INTO t VALUES {}", values.join(", ")));
            values.clear();
        }
    }
    if !values.is_empty() {
        ok(s, &format!("INSERT INTO t VALUES {}", values.join(", ")));
    }
}

const PREDICATES: &[&str] = &[
    "cat = 0",
    "cat = 17",
    "cat < 100",
    "cat > 900",
    "cat IN (1, 2, 3)",
    "cat <> 0",
    "score < 500",
    "score BETWEEN 1400 AND 1600",
    "score > 2500",
    "score >= 1000 AND score < 2000",
    "tag = 'k07'",
    "tag IS NULL",
    "tag IS NOT NULL",
    "cat = 0 AND score < 1000",
];

/// q-error of every predicate in `PREDICATES`, printed as a table.
fn q_errors(s: &mut Session, label: &str) -> Vec<f64> {
    eprintln!("-- {label}");
    PREDICATES
        .iter()
        .map(|p| {
            let est = estimate(s, &format!("SELECT * FROM t WHERE {p}"), "Seq Scan");
            let actual = count(s, &format!("SELECT count(*) FROM t WHERE {p}"));
            let q = q_error(est, actual);
            eprintln!("{p:<32} est {est:>7}  actual {actual:>7}  q {q:>6.2}");
            q
        })
        .collect()
}

#[test]
fn analyze_makes_the_estimates_follow_the_data() {
    let dir = TempDir::new("stats-q");
    let mut s = Session::new(open(&dir));
    skewed(&mut s, 20_000);

    let show = "SELECT cat, count(*) FROM t WHERE score BETWEEN 1400 AND 1600 AND tag IS NOT NULL \
                GROUP BY cat ORDER BY cat LIMIT 20";
    let before = q_errors(&mut s, "before ANALYZE (defaults)");
    eprintln!("{}", explain(&mut s, show).join("\n"));
    assert_eq!(
        s.query("ANALYZE t").unwrap()[0].tag,
        loopdb::sql::Outcome::Command("ANALYZE".into())
    );
    let after = q_errors(&mut s, "after ANALYZE");
    eprintln!("{}", explain(&mut s, show).join("\n"));
    let filter = "score BETWEEN 1400 AND 1600 AND tag IS NOT NULL";
    let kept = count(&mut s, &format!("SELECT count(*) FROM t WHERE {filter}"));
    let groups = s
        .query(&format!("SELECT cat FROM t WHERE {filter} GROUP BY cat"))
        .unwrap()[0]
        .rows
        .len();
    eprintln!("actual: scan keeps {kept} rows in {groups} groups");
    let scan = estimate(&mut s, show, "Seq Scan");
    assert!(q_error(scan, kept) < 1.1, "{scan} vs {kept}");

    let (mb, ma) = (median(before), median(after.clone()));
    let worst = after.iter().cloned().fold(1.0, f64::max);
    eprintln!("median q-error: before {mb:.2}, after {ma:.2}; worst after {worst:.2}");
    assert!(mb > 5.0, "the defaults should be far off here: {mb}");
    assert!(ma < 1.1, "median q-error after ANALYZE: {ma}");
    // The worst cases are rare values (about 12 rows each): not MCVs, so
    // assumed to share the rest evenly; their real counts scatter around
    // that by chance (Poisson: ±√12). No statistic short of storing every
    // value fixes that.
    assert!(worst < 2.5, "worst q-error after ANALYZE: {worst}");
    // The table itself, exactly (the row count is counted, not sampled).
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 20_000.0);
    // 50 tags and NULL, which GROUP BY keeps as a group of its own.
    let q = "SELECT tag, count(*) FROM t GROUP BY tag";
    assert_eq!(estimate(&mut s, q, "HashAggregate"), 51.0);
    assert_eq!(s.query(q).unwrap()[0].rows.len(), 51);
}

/// Above `SAMPLE_ROWS` the statistics come from a sample; still close.
#[test]
fn a_sampled_table_is_estimated_well_too() {
    let dir = TempDir::new("stats-sample");
    let mut s = Session::new(open(&dir));
    skewed(&mut s, 60_000);
    ok(&mut s, "ANALYZE t");
    let q = q_errors(&mut s, "60k rows, 30k sampled");
    assert!(median(q.clone()) < 1.1, "{q:?}");
    assert!(q.iter().all(|&x| x < 2.5), "{q:?}");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 60_000.0);
    // `id` grows with insertion order: a sample of the first 30 000 rows
    // only would put the whole histogram below 30 000.
    let q = "SELECT * FROM t WHERE id >= 45000";
    let late = estimate(&mut s, q, "Index Scan");
    assert!(q_error(late, 15_000.0) < 1.1, "{late}");
}

#[test]
fn joins_aggregates_and_limits_are_estimated() {
    let dir = TempDir::new("stats-join");
    let mut s = Session::new(open(&dir));
    ok(
        &mut s,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, region BIGINT)",
    );
    ok(
        &mut s,
        "CREATE TABLE b (id BIGINT PRIMARY KEY, a_id BIGINT)",
    );
    let rows: Vec<String> = (0..1000).map(|i| format!("({i}, {})", i % 7)).collect();
    ok(&mut s, &format!("INSERT INTO a VALUES {}", rows.join(", ")));
    for chunk in 0..20 {
        let rows: Vec<String> = (0..1000)
            .map(|j| {
                let i = chunk * 1000 + j;
                format!("({i}, {})", i % 1000)
            })
            .collect();
        ok(&mut s, &format!("INSERT INTO b VALUES {}", rows.join(", ")));
    }
    ok(&mut s, "ANALYZE");

    // The joined row count does not depend on the join method (every
    // method checks the same conditions).
    let q = "SELECT * FROM a JOIN b ON b.a_id = a.id";
    let by_cost = estimate(&mut s, q, "Join");
    // Rows per loop of a nested loop's inner side: forced (a hash or merge
    // join reads its inner table once and is cheaper here).
    ok(&mut s, "SET enable_hashjoin = off");
    ok(&mut s, "SET enable_mergejoin = off");
    // And in the written order: these are the estimates of a given order
    // (the planner would start from b, docs/loopdb/19).
    ok(&mut s, "SET join_collapse_limit = 1");

    // a drives, b is scanned per row of a: 20000 × 1/1000 = 20 per loop.
    let joined = estimate(&mut s, q, "Nested Loop");
    assert!(q_error(joined, 20_000.0) < 1.1, "{joined}");
    assert_eq!(joined, by_cost);
    assert_eq!(estimate(&mut s, q, "Seq Scan on b"), 20.0);

    // b drives, a is found by its primary key: exactly one row per loop.
    // (The ON clause is both the index condition and a filter here; it
    // must count once.)
    let q = "SELECT * FROM b JOIN a ON a.id = b.a_id";
    assert_eq!(estimate(&mut s, q, "Index Scan using a_pkey"), 1.0);
    assert!(q_error(estimate(&mut s, q, "Nested Loop"), 20_000.0) < 1.1);
    let q = "SELECT * FROM b JOIN a ON b.a_id = a.id"; // written the other way round
    assert!(q_error(estimate(&mut s, q, "Nested Loop"), 20_000.0) < 1.1);
    // LEFT JOIN: every row of a comes out, matched or not.
    let q = "SELECT * FROM a LEFT JOIN b ON b.a_id = a.id AND b.id < 0";
    assert_eq!(estimate(&mut s, q, "Nested Loop Left Join"), 1000.0);
    assert_eq!(count(&mut s, &q.replace('*', "count(*)")), 1000.0);

    // GROUP BY: one group per distinct value (7 regions).
    let q = "SELECT region, count(*) FROM a GROUP BY region";
    assert_eq!(estimate(&mut s, q, "HashAggregate"), 7.0);
    assert_eq!(estimate(&mut s, "SELECT count(*) FROM a", "Aggregate"), 1.0);
    // 1000 ids × 7 regions, but never more groups than rows.
    let q = "SELECT id, region, count(*) FROM a GROUP BY id, region";
    assert_eq!(estimate(&mut s, q, "HashAggregate"), 1000.0);
    // A sort above the aggregate names the aggregated row's columns.
    let plan = explain(
        &mut s,
        "SELECT region FROM a GROUP BY region ORDER BY region, count(*) DESC",
    );
    assert!(
        plan[0].contains("(key: a.region, count(*) DESC)"),
        "{plan:#?}"
    );
    // LIMIT: no more than asked for.
    assert_eq!(estimate(&mut s, "SELECT * FROM b LIMIT 5", "Limit"), 5.0);
    assert_eq!(
        estimate(&mut s, "SELECT * FROM a LIMIT 10 OFFSET 995", "Limit"),
        5.0
    );
    // A unique lookup with a constant.
    assert_eq!(
        estimate(&mut s, "SELECT * FROM a WHERE id = 3", "Index Scan"),
        1.0
    );
    // DELETE / UPDATE show the rows they would touch.
    assert_eq!(
        estimate(&mut s, "DELETE FROM b WHERE a_id = 3", "Seq Scan"),
        20.0
    );
}

#[test]
fn without_analyze_the_defaults_apply() {
    let dir = TempDir::new("stats-default");
    let mut s = Session::new(open(&dir));
    ok(&mut s, "CREATE TABLE t (a BIGINT, b TEXT)");
    ok(&mut s, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");
    // PostgreSQL's guesses: 1000 rows; `=` keeps 0.5%, `<` a third.
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 1000.0);
    assert_eq!(
        estimate(&mut s, "SELECT * FROM t WHERE a = 1", "Seq Scan"),
        5.0
    );
    assert_eq!(
        estimate(&mut s, "SELECT * FROM t WHERE a < 1", "Seq Scan"),
        333.0
    );
    // A range on one column is one condition: 0.5%, not (1/3)².
    let q = "SELECT * FROM t WHERE a BETWEEN 1 AND 2";
    assert_eq!(estimate(&mut s, q, "Seq Scan"), 5.0);
    // A primary-key lookup is one row, whatever the guess would say (5).
    ok(&mut s, "CREATE TABLE k (id BIGINT PRIMARY KEY, v TEXT)");
    let q = "SELECT * FROM k WHERE id = 1";
    assert_eq!(estimate(&mut s, q, "Index Scan"), 1.0);
}

#[test]
fn statistics_are_transactional_and_go_with_the_table() {
    let dir = TempDir::new("stats-txn");
    let db = open(&dir);
    let mut s = Session::new(db.clone());
    let load = |s: &mut Session, n: usize| {
        let rows: Vec<String> = (0..n).map(|i| format!("({i}, 'v{i}')")).collect();
        ok(s, &format!("INSERT INTO t VALUES {}", rows.join(", ")));
    };
    ok(&mut s, "CREATE TABLE t (a BIGINT, b TEXT)");
    load(&mut s, 50);

    // Rolled back: never happened.
    ok(&mut s, "BEGIN; ANALYZE t; ROLLBACK");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 1000.0);
    // Inside a transaction, the transaction sees its own statistics.
    ok(&mut s, "BEGIN; ANALYZE t");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 50.0);
    ok(&mut s, "COMMIT");

    // Statistics are a snapshot: new rows do not show until the next ANALYZE.
    ok(&mut s, "INSERT INTO t VALUES (1000, 'late')");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 50.0);
    ok(&mut s, "ANALYSE t"); // the British spelling works too
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 51.0);

    // DROP TABLE takes them along: a new `t` is not planned as the old one.
    ok(&mut s, "DROP TABLE t; CREATE TABLE t (a BIGINT, b TEXT)");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 1000.0);
    ok(&mut s, "DROP TABLE t");

    // A table name that is a prefix of another keeps its own statistics.
    ok(
        &mut s,
        "CREATE TABLE t (a BIGINT, b TEXT); CREATE TABLE tt (a BIGINT, b TEXT)",
    );
    load(&mut s, 7);
    ok(&mut s, "INSERT INTO tt VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    ok(&mut s, "ANALYZE");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 7.0);
    assert_eq!(estimate(&mut s, "SELECT * FROM tt", "Seq Scan"), 3.0);
    ok(&mut s, "DROP TABLE tt");
    assert_eq!(estimate(&mut s, "SELECT * FROM t", "Seq Scan"), 7.0);
}

/// Statistics of wide text span several catalog chunks; they survive a
/// restart, and a later, smaller ANALYZE leaves no stale chunk behind.
#[test]
fn statistics_survive_a_restart() {
    let dir = TempDir::new("stats-reopen");
    {
        let mut s = Session::new(open(&dir));
        ok(&mut s, "CREATE TABLE w (k BIGINT, wide TEXT)");
        let pad = "x".repeat(300);
        for chunk in 0..5 {
            let rows: Vec<String> = (0..200)
                .map(|j| {
                    let i = chunk * 200 + j;
                    format!("({}, '{i:04}{pad}')", i % 3)
                })
                .collect();
            ok(&mut s, &format!("INSERT INTO w VALUES {}", rows.join(", ")));
        }
        ok(&mut s, "ANALYZE w");
    }
    let mut s = Session::new(open(&dir));
    assert_eq!(
        estimate(&mut s, "SELECT * FROM w", "Seq Scan"),
        1000.0 /* real */
    );
    assert_eq!(
        estimate(&mut s, "SELECT * FROM w WHERE k = 1", "Seq Scan"),
        333.0
    );
    let half = estimate(&mut s, "SELECT * FROM w WHERE wide < '0500'", "Seq Scan");
    assert!(q_error(half, 500.0) < 1.1, "{half}");
    // Shrink: the old, many-chunk statistics are replaced whole.
    ok(
        &mut s,
        "DELETE FROM w WHERE k > 0; UPDATE w SET wide = 'short'",
    );
    ok(&mut s, "ANALYZE w");
    assert_eq!(estimate(&mut s, "SELECT * FROM w", "Seq Scan"), 334.0);
    assert_eq!(
        estimate(&mut s, "SELECT * FROM w WHERE wide = 'short'", "Seq Scan"),
        334.0
    );
}

#[test]
fn only_the_owner_analyzes() {
    let dir = TempDir::new("stats-priv");
    let db = open(&dir);
    let mut admin = Session::new(db.clone());
    ok(
        &mut admin,
        "CREATE TABLE theirs (a BIGINT); INSERT INTO theirs VALUES (1)",
    );
    ok(&mut admin, "GRANT CREATE ON DATABASE loopdb TO alice");
    ok(&mut admin, "GRANT SELECT ON theirs TO alice");
    let mut alice = Session::with_identity(
        db.clone(),
        Identity {
            name: "alice".into(),
            superuser: false,
            accounts: None,
        },
    );
    ok(
        &mut alice,
        "CREATE TABLE mine (a BIGINT); INSERT INTO mine VALUES (1), (2)",
    );

    // Even with SELECT: statistics are the owner's business.
    fails(&mut alice, "ANALYZE theirs", "42501");
    // A bare ANALYZE does what it may and skips the rest.
    ok(&mut alice, "ANALYZE");
    assert_eq!(estimate(&mut alice, "SELECT * FROM mine", "Seq Scan"), 2.0);
    assert_eq!(
        estimate(&mut admin, "SELECT * FROM theirs", "Seq Scan"),
        1000.0
    );
    // A superuser's bare ANALYZE covers everything, others' tables too.
    ok(&mut alice, "INSERT INTO mine VALUES (3)");
    ok(&mut admin, "ANALYZE");
    assert_eq!(
        estimate(&mut admin, "SELECT * FROM theirs", "Seq Scan"),
        1.0
    );
    assert_eq!(estimate(&mut alice, "SELECT * FROM mine", "Seq Scan"), 3.0);
}

#[test]
fn syntax() {
    let dir = TempDir::new("stats-syntax");
    let mut s = Session::new(open(&dir));
    ok(&mut s, "CREATE TABLE t (a BIGINT)");
    ok(&mut s, "ANALYZE; analyze t; ANALYSE");
    fails(&mut s, "ANALYZE missing", "42P01");
    fails(&mut s, "EXPLAIN ANALYZE SELECT * FROM t", "0A000");
}
