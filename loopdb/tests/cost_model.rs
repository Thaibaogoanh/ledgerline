//! The cost model (src/sql/cost.rs, docs/loopdb/17-cost-model.md): which
//! access path the planner picks, and that every path returns the same rows.
//!
//! The timings behind the constants are in `examples/cost_calibrate.rs`;
//! these tests check decisions, which do not depend on the machine.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::Session;
use loopdb::{Database, Options};

fn open_with(dir: &TempDir, cache_pages: usize) -> Database {
    Database::open(
        dir.path().join("c.db"),
        Options {
            cache_pages,
            ..Options::default()
        },
    )
    .unwrap()
}

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

#[track_caller]
fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.last()
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                .collect()
        })
        .collect()
}

fn one(s: &mut Session, sql: &str) -> String {
    rows(s, sql)[0][0].clone()
}

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Total cost of the top node: `(cost=S..T rows=N)`.
fn top_cost(s: &mut Session, sql: &str) -> f64 {
    let plan = explain(s, sql);
    let first = plan.lines().next().unwrap();
    let at = first
        .find("..")
        .unwrap_or_else(|| panic!("no cost: {first}"));
    let end = first[at..].find(' ').unwrap() + at;
    first[at + 2..end].parse().unwrap()
}

fn set(s: &mut Session, seq: bool, index: bool, sort: bool) {
    let b = |x: bool| if x { "on" } else { "off" };
    ok(s, &format!("SET enable_seqscan = {}", b(seq)));
    ok(s, &format!("SET enable_indexscan = {}", b(index)));
    ok(s, &format!("SET enable_sort = {}", b(sort)));
}

/// `t(id, k, status, nk)`, 20,000 rows:
/// - `k`: a permutation of the ids, NOT NULL, indexed: uniform;
/// - `status`: 'done' 95%, 'open' 4%, 'stuck' 1%, indexed: skewed;
/// - `nk`: like `k` but NULL in every tenth row, indexed.
fn table(s: &mut Session, n: i64) {
    ok(
        s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, status TEXT, nk BIGINT, pad TEXT)",
    );
    let mut rng = Rng::new(7);
    let mut perm: Vec<i64> = (0..n).collect();
    for i in (1..perm.len()).rev() {
        perm.swap(i, rng.below(i as u64 + 1) as usize);
    }
    ok(s, "BEGIN");
    for chunk in (0..n).collect::<Vec<_>>().chunks(500) {
        let vals: Vec<String> = chunk
            .iter()
            .map(|&i| {
                let status = match i % 100 {
                    0 => "stuck",
                    1..=4 => "open",
                    _ => "done",
                };
                let nk = if i % 10 == 3 {
                    "NULL".to_string()
                } else {
                    perm[i as usize].to_string()
                };
                format!(
                    "({i},{},'{status}',{nk},'{}')",
                    perm[i as usize],
                    "x".repeat(40)
                )
            })
            .collect();
        ok(s, &format!("INSERT INTO t VALUES {}", vals.join(",")));
    }
    ok(s, "COMMIT");
    ok(s, "CREATE INDEX t_k ON t (k)");
    ok(s, "CREATE INDEX t_status ON t (status)");
    ok(s, "CREATE INDEX t_nk ON t (nk)");
    ok(s, "ANALYZE t");
}

#[test]
fn selectivity_decides_between_index_and_full_scan() {
    let dir = TempDir::new("cost-sel");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 20_000);

    // Few rows: the index. Many rows: one lookup per row costs more than
    // reading the whole table in order.
    let p = explain(&mut s, "SELECT * FROM t WHERE k < 20");
    assert!(p.contains("Index Scan using t_k"), "{p}");
    let p = explain(&mut s, "SELECT * FROM t WHERE k < 10000");
    assert!(p.starts_with("Seq Scan on t"), "{p}");

    // The same column, skew decides: the rule-based planner used the index
    // for every `status = ...`, 19,000 random lookups for 'done'.
    let p = explain(&mut s, "SELECT * FROM t WHERE status = 'stuck'");
    assert!(p.contains("Index Scan using t_status"), "{p}");
    let p = explain(&mut s, "SELECT * FROM t WHERE status = 'done'");
    assert!(p.starts_with("Seq Scan on t"), "{p}");

    // A primary-key range never loses to a full scan: same rows in the
    // same order, fewer of them.
    let p = explain(&mut s, "SELECT * FROM t WHERE id >= 100");
    assert!(p.contains("Index Scan using t_pkey"), "{p}");

    // The hot path: one row by its key, whatever the statistics.
    let p = explain(&mut s, "SELECT * FROM t WHERE id = 5");
    assert!(p.contains("t_pkey") && p.contains("rows=1)"), "{p}");
}

#[test]
fn the_planner_picks_the_cheapest_of_the_forced_plans() {
    let dir = TempDir::new("cost-min");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 20_000);
    let queries = [
        "SELECT * FROM t WHERE k < 20",
        "SELECT * FROM t WHERE k < 3000",
        "SELECT * FROM t WHERE k < 15000",
        "SELECT * FROM t WHERE status = 'open'",
        "SELECT * FROM t WHERE status = 'done' AND k < 100",
        "SELECT * FROM t ORDER BY k LIMIT 5",
        "SELECT * FROM t ORDER BY k",
        "SELECT * FROM t WHERE k > 19000 ORDER BY k",
        "SELECT count(*) FROM t WHERE nk BETWEEN 10 AND 30",
    ];
    for q in queries {
        set(&mut s, true, true, true);
        let chosen = top_cost(&mut s, q);
        // Each alternative's own cost, without the disable penalty.
        set(&mut s, false, true, true);
        let index = top_cost(&mut s, q);
        set(&mut s, true, false, true);
        let full = top_cost(&mut s, q);
        let best = [index, full]
            .into_iter()
            .filter(|c| *c < 1e9)
            .fold(f64::INFINITY, f64::min);
        assert!(
            (chosen - best).abs() <= 1e-6 * best.max(1.0),
            "{q}: chose {chosen}, alternatives index {index} full {full}"
        );
    }
}

#[test]
fn order_by_limit_reads_the_index_and_stops_early() {
    let dir = TempDir::new("cost-order");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 20_000);

    let q = "SELECT id, k FROM t ORDER BY k LIMIT 5";
    let p = explain(&mut s, q);
    assert!(
        p.contains("Index Scan using t_k") && !p.contains("Sort"),
        "{p}"
    );
    let got = rows(&mut s, q);
    let ks: Vec<&str> = got.iter().map(|r| r[1].as_str()).collect();
    assert_eq!(ks, ["0", "1", "2", "3", "4"]);

    // Without LIMIT every row is read anyway: reading them in order costs
    // a lookup each, more than a scan and a sort.
    let p = explain(&mut s, "SELECT * FROM t ORDER BY k");
    assert!(p.contains("Sort") && p.contains("Seq Scan on t"), "{p}");

    // Equality on the leading column, ORDER BY the next one (the primary
    // key, part of every index entry): no sort.
    let p = explain(
        &mut s,
        "SELECT id FROM t WHERE status = 'stuck' ORDER BY id",
    );
    assert!(
        p.contains("Index Scan using t_status") && !p.contains("Sort"),
        "{p}"
    );
    let got = rows(
        &mut s,
        "SELECT id FROM t WHERE status = 'stuck' ORDER BY id",
    );
    let want: Vec<String> = (0..200).map(|i| (i * 100).to_string()).collect();
    assert_eq!(got.iter().map(|r| r[0].clone()).collect::<Vec<_>>(), want);
}

#[test]
fn a_nullable_index_does_not_replace_the_sort() {
    // The index sorts NULL first; ORDER BY puts it last. Reading `t_nk` in
    // order would return the NULL rows first: wrong.
    let dir = TempDir::new("cost-null");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 20_000);
    set(&mut s, true, true, false); // a sort is now the expensive choice

    let q = "SELECT nk FROM t ORDER BY nk";
    let p = explain(&mut s, q);
    assert!(p.contains("Sort"), "{p}");
    let got = rows(&mut s, q);
    assert_eq!(got[0][0], "0");
    assert_eq!(got.last().unwrap()[0], "NULL");
    assert_eq!(got.iter().filter(|r| r[0] == "NULL").count(), 2000);

    // A range on the column rejects NULL rows: the index order is then
    // the ORDER BY order.
    let q = "SELECT nk FROM t WHERE nk >= 0 ORDER BY nk LIMIT 3";
    let p = explain(&mut s, q);
    assert!(
        p.contains("Index Scan using t_nk") && !p.contains("Sort"),
        "{p}"
    );
    assert_eq!(rows(&mut s, q), [["0"], ["1"], ["2"]]);
}

#[test]
fn every_forced_plan_returns_the_same_rows() {
    let dir = TempDir::new("cost-same");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 5_000);
    let queries = [
        "SELECT id FROM t WHERE k < 40 ORDER BY id",
        "SELECT id, nk FROM t WHERE nk < 40 ORDER BY nk, id",
        "SELECT nk FROM t ORDER BY nk LIMIT 20",
        "SELECT nk FROM t ORDER BY nk",
        "SELECT id FROM t WHERE status = 'stuck' ORDER BY id",
        "SELECT k FROM t WHERE status = 'open' ORDER BY k LIMIT 7",
        "SELECT status, count(*) FROM t WHERE k < 500 GROUP BY status ORDER BY status",
        "SELECT id FROM t WHERE k >= 4990 ORDER BY k",
        "SELECT a.id FROM t a JOIN t b ON b.id = a.k WHERE a.k < 30 ORDER BY a.id",
    ];
    for q in queries {
        set(&mut s, true, true, true);
        let want = rows(&mut s, q);
        for (seq, index, sort) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
            (false, true, false),
        ] {
            set(&mut s, seq, index, sort);
            assert_eq!(
                rows(&mut s, q),
                want,
                "{q} with seqscan={seq} indexscan={index} sort={sort}\n{}",
                explain(&mut s, q)
            );
        }
    }
}

#[test]
fn a_table_bigger_than_the_cache_moves_the_crossover() {
    // 5% of the rows: with the table in cache the index wins (a lookup is
    // about 9 rows of full scan, and 1,000 lookups cost less than 20,000
    // rows). With a cache of 16 pages almost every lookup reads a page from
    // the file, while the full scan reads each page once, in order.
    let q = "SELECT * FROM t WHERE k < 1000";
    let dir = TempDir::new("cost-cache");
    {
        let mut s = Session::new(open_with(&dir, 4096));
        table(&mut s, 20_000);
        let p = explain(&mut s, q);
        assert!(p.contains("Index Scan using t_k"), "{p}");
    }
    let mut s = Session::new(open_with(&dir, 16));
    let p = explain(&mut s, q);
    assert!(p.starts_with("Seq Scan on t"), "{p}");
    // Very few rows still go through the index.
    let p = explain(&mut s, "SELECT * FROM t WHERE k < 3");
    assert!(p.contains("Index Scan using t_k"), "{p}");
}

#[test]
fn update_and_delete_choose_by_cost_too() {
    let dir = TempDir::new("cost-dml");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 20_000);
    let p = explain(&mut s, "UPDATE t SET pad = 'y' WHERE status = 'stuck'");
    assert!(p.contains("Index Scan using t_status"), "{p}");
    let p = explain(&mut s, "DELETE FROM t WHERE status = 'done'");
    assert!(p.contains("Seq Scan on t"), "{p}");
    ok(&mut s, "UPDATE t SET pad = 'y' WHERE status = 'stuck'");
    assert_eq!(one(&mut s, "SELECT count(*) FROM t WHERE pad = 'y'"), "200");
    ok(&mut s, "DELETE FROM t WHERE status = 'done'");
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "1000");
}

#[test]
fn planner_settings() {
    let dir = TempDir::new("cost-set");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 2_000);
    assert_eq!(one(&mut s, "SHOW enable_seqscan"), "on");
    ok(&mut s, "SET enable_seqscan TO 'off'");
    assert_eq!(one(&mut s, "SHOW enable_seqscan"), "off");
    // Disabled is a penalty, not a ban: with no index the scan still runs.
    let p = explain(&mut s, "SELECT * FROM t WHERE pad = 'x'");
    assert!(p.starts_with("Seq Scan on t"), "{p}");
    assert_eq!(one(&mut s, "SELECT count(*) FROM t WHERE pad = 'x'"), "0");
    ok(&mut s, "SET enable_seqscan = true");
    ok(&mut s, "SET enable_indexscan = 0");
    assert_eq!(one(&mut s, "SHOW enable_indexscan"), "off");
    let p = explain(&mut s, "SELECT * FROM t WHERE k < 3");
    assert!(p.starts_with("Seq Scan on t"), "{p}");
    match s.query("SET enable_sort = maybe") {
        Err(e) => assert_eq!(e.sqlstate(), "22023"),
        Ok(_) => panic!("accepted a non-boolean"),
    }
    // Settings belong to the session.
    let mut other = Session::new(s.database());
    assert_eq!(one(&mut other, "SHOW enable_indexscan"), "on");
    // Other names are still accepted and ignored (drivers send them).
    ok(&mut s, "SET application_name = 'x'");
}

#[test]
fn explain_shows_startup_and_total_cost() {
    let dir = TempDir::new("cost-explain");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 2_000);
    let p = explain(&mut s, "SELECT * FROM t ORDER BY k LIMIT 5");
    // Limit over an index scan: startup is the descent, total a fraction
    // of the scan.
    let first = p.lines().next().unwrap();
    assert!(first.starts_with("Limit  (cost="), "{p}");
    let p = explain(
        &mut s,
        "SELECT status, count(*) FROM t GROUP BY status ORDER BY status",
    );
    // Sort and aggregate return nothing before reading all their input:
    // startup equals total.
    for line in p.lines().take(2) {
        let c = &line[line.find("cost=").unwrap() + 5..];
        let (start, rest) = c.split_once("..").unwrap();
        let total = rest.split(' ').next().unwrap();
        assert_eq!(start, total, "{line}");
    }
}

/// Estimated rows of the top node.
fn est(s: &mut Session, sql: &str) -> u64 {
    let plan = explain(s, sql);
    let first = plan.lines().next().unwrap();
    let at = first
        .rfind(" rows=")
        .unwrap_or_else(|| panic!("no rows: {first}"))
        + 6;
    first[at..].trim_end_matches(')').parse().unwrap()
}

/// The session caches decoded statistics by the stamp ANALYZE writes. A
/// new ANALYZE, a rolled-back one and a recreated table must each be seen
/// by the very next plan of the same session.
#[test]
fn cached_statistics_follow_every_analyze() {
    let dir = TempDir::new("cost-cache");
    let mut s = Session::new(open_with(&dir, 4096));
    let fill = |s: &mut Session, c: i64| {
        ok(s, "CREATE TABLE w (id BIGINT PRIMARY KEY, c BIGINT)");
        ok(s, "CREATE INDEX w_c ON w (c)");
        ok(s, "BEGIN");
        for i in 0..1000 {
            ok(s, &format!("INSERT INTO w VALUES ({i}, {c})"));
        }
        ok(s, "COMMIT");
        ok(s, "ANALYZE w");
    };
    let q = |c: i64| format!("SELECT id FROM w WHERE c = {c}");
    fill(&mut s, 1);
    assert_eq!(est(&mut s, &q(1)), 1000);

    ok(&mut s, "UPDATE w SET c = 2");
    ok(&mut s, "ANALYZE w");
    assert_eq!(est(&mut s, &q(2)), 1000);
    assert!(est(&mut s, &q(1)) < 10);

    // Planned (and cached) inside the transaction, then rolled back: the
    // stamp in the catalog is the committed one again.
    ok(&mut s, "BEGIN");
    ok(&mut s, "UPDATE w SET c = 3");
    ok(&mut s, "ANALYZE w");
    assert_eq!(est(&mut s, &q(3)), 1000);
    ok(&mut s, "ROLLBACK");
    assert_eq!(est(&mut s, &q(2)), 1000);
    assert!(est(&mut s, &q(3)) < 10);

    // Another session's ANALYZE.
    let mut other = Session::new(s.database());
    ok(&mut other, "UPDATE w SET c = 4");
    ok(&mut other, "ANALYZE w");
    assert_eq!(est(&mut s, &q(4)), 1000);

    // Dropped: no statistics, defaults. Recreated with the same columns.
    ok(&mut s, "DROP TABLE w");
    fill(&mut s, 5);
    assert_eq!(est(&mut s, &q(5)), 1000);
    assert!(est(&mut s, &q(4)) < 10);
}

/// A primary-key range beats the full scan whatever the statistics say,
/// so it is chosen without them, unless index scans are disabled.
#[test]
fn a_primary_key_range_needs_no_statistics() {
    let dir = TempDir::new("cost-pk");
    let mut s = Session::new(open_with(&dir, 4096));
    ok(&mut s, "CREATE TABLE p (id BIGINT PRIMARY KEY, v BIGINT)");
    ok(&mut s, "INSERT INTO p VALUES (1, 1), (2, 2), (3, 3)");
    let q = "SELECT v FROM p WHERE id >= 2";
    assert!(
        explain(&mut s, q).contains("Index Scan"),
        "{}",
        explain(&mut s, q)
    );
    set(&mut s, true, false, true);
    assert!(
        explain(&mut s, q).contains("Seq Scan"),
        "{}",
        explain(&mut s, q)
    );
    set(&mut s, false, false, true);
    assert!(
        explain(&mut s, q).contains("Index Scan"),
        "{}",
        explain(&mut s, q)
    );
    assert_eq!(rows(&mut s, q), vec![vec!["2"], vec!["3"]]);
}

/// `(startup, total)` of the first EXPLAIN line that contains `node`.
fn node_cost(plan: &str, node: &str) -> (f64, f64) {
    let line = plan
        .lines()
        .find(|l| l.contains(node))
        .unwrap_or_else(|| panic!("no {node} in\n{plan}"));
    let c = &line[line.find("cost=").unwrap() + 5..];
    let (start, rest) = c.split_once("..").unwrap();
    let total = rest.split(' ').next().unwrap();
    (start.parse().unwrap(), total.parse().unwrap())
}

#[track_caller]
fn close(got: (f64, f64), want: (f64, f64), what: &str) {
    // EXPLAIN prints two decimals.
    let near = |a: f64, b: f64| (a - b).abs() <= 0.006 + b.abs() * 1e-12;
    assert!(
        near(got.0, want.0) && near(got.1, want.1),
        "{what}: EXPLAIN {got:?}, formula {want:?}"
    );
}

/// The formulas of docs/loopdb/17-cost-model.md §2, written out again here
/// from the constants and the table's statistics, against what EXPLAIN
/// prints. The decision tests above only see which plan wins; these see
/// every term (a term that never changes a decision on these tables would
/// otherwise go unchecked).
#[test]
fn explain_costs_follow_the_documented_formulas() {
    use loopdb::sql::cost::{
        DESCENT_LEVEL, DISABLED, HASH_BUILD, HASH_PROBE, MATCH_ROW, MERGE_STEP, OPERATOR, ROW,
        SEQ_PAGE_MISS, SORT,
    };
    let dir = TempDir::new("cost-formulas");
    let cache = 16.0;
    let mut s = Session::new(open_with(&dir, cache as usize));
    table(&mut s, 2_000);
    let db = s.database();
    let tx = db.begin_read();
    let def = loopdb::sql::catalog::require_table(&tx, "t").unwrap();
    let st = loopdb::sql::catalog::get_stats(&tx, &def).unwrap().unwrap();
    drop(tx);
    let (n, pages) = (st.rows as f64, st.pages as f64);
    // The measured page count, not the 50-rows-per-page guess, and more
    // pages than the cache holds.
    assert!(pages > cache && pages != (n / 50.0).ceil(), "{pages} pages");
    let miss = 1.0 - cache / pages;
    let depth = |leaves: f64| {
        if leaves <= 1.0 {
            1.0
        } else {
            1.0 + (leaves.ln() / 300f64.ln()).ceil() // fan-out 300
        }
    };
    assert_eq!(depth(pages), 2.0);
    let seq = |conds: f64| n * (ROW + OPERATOR * conds) + pages * miss * SEQ_PAGE_MISS;

    // Full scan: CPU per row and condition, plus the pages not cached.
    let p = explain(&mut s, "SELECT id FROM t WHERE pad <> '' AND k >= 0");
    close(node_cost(&p, "Seq Scan"), (0.0, seq(2.0)), "full scan");

    // One row by primary key: a descent, then one row on one page.
    let p = explain(&mut s, "SELECT id FROM t WHERE id = 5");
    let startup = depth(pages) * DESCENT_LEVEL;
    let lookup = (startup, startup + (ROW + OPERATOR) + miss * SEQ_PAGE_MISS);
    close(
        node_cost(&p, "Index Scan using t_pkey"),
        lookup,
        "pk lookup",
    );

    // Sort: n log2 n, nothing out before the last input row.
    let sorted = seq(0.0) + n * n.log2() * SORT;
    let p = explain(&mut s, "SELECT id FROM t ORDER BY pad");
    close(node_cost(&p, "Sort"), (sorted, sorted), "sort");
    // A LIMIT above a sort saves nothing.
    let p = explain(&mut s, "SELECT id FROM t ORDER BY pad LIMIT 5");
    close(node_cost(&p, "Limit"), (sorted, sorted), "limit over sort");

    // A LIMIT above a streaming scan reads LIMIT + OFFSET of its rows.
    let p = explain(&mut s, "SELECT id FROM t LIMIT 5 OFFSET 100");
    close(
        node_cost(&p, "Limit"),
        (0.0, 105.0 / n * seq(0.0)),
        "limit over scan",
    );

    // Joins, each method forced (the others get the disabled penalty).
    // One match per outer row (`id` and `k` are both permutations), one
    // join condition.
    let only = |s: &mut Session, m: &str| {
        for x in ["nestloop", "hashjoin", "mergejoin"] {
            ok(
                s,
                &format!("SET enable_{x} = {}", if x == m { "on" } else { "off" }),
            );
        }
    };
    let per_match = MATCH_ROW + OPERATOR;
    // Nested loop: the inner side once per outer row.
    only(&mut s, "nestloop");
    let p = explain(&mut s, "SELECT a.id FROM t a JOIN t b ON b.id = a.k");
    let join = (lookup.0, seq(0.0) + n * lookup.1);
    close(node_cost(&p, "Nested Loop"), join, "nested loop");
    // Hash join: read and hash the inner table once (before the first
    // outer row), then one probe per outer row.
    only(&mut s, "hashjoin");
    let p = explain(&mut s, "SELECT a.id FROM t a JOIN t b ON b.id = a.k");
    let built = seq(0.0) + n * HASH_BUILD;
    close(node_cost(&p, "Hash  "), (built, built), "hash");
    let join = (built, seq(0.0) + built + n * (HASH_PROBE + per_match));
    close(node_cost(&p, "Hash Join"), join, "hash join");
    // Merge join: the outer side in primary-key order, the inner sorted
    // on its key, one forward step per row on each side.
    only(&mut s, "mergejoin");
    let p = explain(&mut s, "SELECT a.id FROM t a JOIN t b ON b.k = a.id");
    let ready = seq(0.0) + n * n.log2() * SORT;
    close(node_cost(&p, "Sort"), (ready, ready), "merge sort");
    let join = (
        ready,
        seq(0.0) + ready + n * MERGE_STEP + n * (MERGE_STEP + per_match),
    );
    close(node_cost(&p, "Merge Join"), join, "merge join");
    only(&mut s, "none");
    let p = explain(&mut s, "SELECT a.id FROM t a JOIN t b ON b.k = a.id");
    let (start, total) = node_cost(&p, "Join");
    assert!(start >= DISABLED && total >= DISABLED, "{p}");
    for x in ["nestloop", "hashjoin", "mergejoin"] {
        ok(&mut s, &format!("SET enable_{x} = on"));
    }

    // Disabled paths: + DISABLED, startup included, so a LIMIT keeps all
    // of it (startup + fraction of the rest).
    ok(&mut s, "SET enable_seqscan = off");
    let p = explain(&mut s, "SELECT id FROM t LIMIT 5 OFFSET 100");
    let scan = (DISABLED, DISABLED + seq(0.0));
    close(node_cost(&p, "Seq Scan"), scan, "disabled scan");
    let limited = (DISABLED, DISABLED + 105.0 / n * seq(0.0));
    close(node_cost(&p, "Limit"), limited, "limit over disabled scan");
    ok(&mut s, "SET enable_seqscan = on");
    ok(&mut s, "SET enable_sort = off");
    let p = explain(&mut s, "SELECT id FROM t ORDER BY pad");
    let off = sorted + DISABLED;
    close(node_cost(&p, "Sort"), (off, off), "disabled sort");
}

/// Which ORDER BY an index scan can serve, past the single-column cases:
/// a column fixed by `=` may appear anywhere in ORDER BY, and only the
/// column the range bounds is free of NULLs, not the ones after it.
#[test]
fn index_order_with_fixed_and_nullable_columns() {
    let dir = TempDir::new("cost-order");
    let mut s = Session::new(open_with(&dir, 4096));
    table(&mut s, 5_000);
    ok(&mut s, "CREATE INDEX t_status_nk ON t (status, nk)");
    ok(&mut s, "ANALYZE t");

    // `status` is fixed: ORDER BY status, nk is the index order. `nk` may
    // be NULL, so only with `nk` bounded too.
    let q = "SELECT id FROM t WHERE status = 'stuck' AND nk >= 0 ORDER BY status, nk";
    let p = explain(&mut s, q);
    assert!(p.contains("t_status_nk") && !p.contains("Sort"), "{p}");

    // Ranged on `status`, then ordered by the nullable `nk`: the index has
    // NULL first within each status, ORDER BY puts it last, so this needs
    // a sort, whichever path reads the rows.
    let q = "SELECT status, nk, id FROM t WHERE status > 'done' ORDER BY status, nk, id";
    set(&mut s, false, true, true);
    let p = explain(&mut s, q);
    assert!(p.contains("t_status") && p.contains("Sort"), "{p}");
    let by_index = rows(&mut s, q);
    set(&mut s, true, false, true);
    let by_scan = rows(&mut s, q);
    assert_eq!(by_index, by_scan);
    assert!(by_index.iter().any(|r| r[1] == "NULL"));
}
