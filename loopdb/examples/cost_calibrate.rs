//! Measure what the planner's cost constants stand for (docs/loopdb/17).
//!
//!     cargo run --release --example cost_calibrate [rows]
//!
//! Builds `t(id PRIMARY KEY, k, v, pad)` where `k` is a random permutation
//! of the ids (so an index on `k` visits rows in random primary-key order),
//! then times, per row:
//!
//! - a full scan with one condition, and with three (the operator cost);
//! - a primary-key range scan;
//! - a range scan of the secondary index on `k` (index entry + row lookup);
//! - sorting (materialize + compare), at two sizes to separate n from log n.
//!
//! Every number is the median of five runs, in nanoseconds, and is also
//! printed relative to one full-scan row, the planner's cost unit.

use std::time::Instant;

use loopdb::sql::{catalog, Session};
use loopdb::{BTree, Database, Options};

fn median_ns(s: &mut Session, sql: &str) -> f64 {
    let mut v: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            s.query(sql).unwrap();
            t.elapsed().as_nanos() as f64
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[2]
}

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().unwrap())
        .unwrap_or(200_000);
    let dir = std::env::temp_dir().join(format!("loopdb-cost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("c.db"), Options::default()).unwrap();
    let mut s = Session::new(db);
    s.query("CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, v BIGINT, pad TEXT)")
        .unwrap();

    // k = a fixed pseudo-random permutation of 0..n (multiplicative hash
    // with a multiplier coprime to n is a bijection mod n).
    let mut mult: i64 = 2_654_435_761 % n;
    while gcd(mult, n) != 1 {
        mult += 1;
    }
    let t0 = Instant::now();
    s.query("BEGIN").unwrap();
    let batch = 500;
    let mut i = 0;
    while i < n {
        let mut sql = String::from("INSERT INTO t VALUES ");
        for j in i..(i + batch).min(n) {
            if j > i {
                sql.push(',');
            }
            let k = (j as i128 * mult as i128 % n as i128) as i64;
            sql.push_str(&format!("({j},{k},{},'pad-{:032}')", j % 1000, j));
        }
        s.query(&sql).unwrap();
        i += batch;
    }
    s.query("COMMIT").unwrap();
    s.query("CREATE INDEX t_k ON t (k)").unwrap();
    s.query("ANALYZE t").unwrap();
    eprintln!("loaded {n} rows in {:.1} s", t0.elapsed().as_secs_f64());

    let nf = n as f64;
    // Always the plan we mean to time, whatever the planner would choose.
    s.query("SET enable_seqscan = off").unwrap();
    s.query("SET enable_indexscan = on").unwrap();
    let r = n / 10;
    let pk = median_ns(
        &mut s,
        &format!("SELECT count(*) FROM t WHERE id >= {r} AND id < {}", 2 * r),
    ) / r as f64;
    let ix = median_ns(
        &mut s,
        &format!("SELECT count(*) FROM t WHERE k >= {r} AND k < {}", 2 * r),
    ) / r as f64;
    let r_small = (n / 1000).max(10);
    let ix_small = median_ns(
        &mut s,
        &format!(
            "SELECT count(*) FROM t WHERE k >= {r} AND k < {}",
            r + r_small
        ),
    ) / r_small as f64;

    s.query("SET enable_seqscan = on").unwrap();
    s.query("SET enable_indexscan = off").unwrap();
    let seq1 = median_ns(&mut s, "SELECT count(*) FROM t WHERE v < 0") / nf;
    let seq3 = median_ns(
        &mut s,
        "SELECT count(*) FROM t WHERE v < 0 OR v < -1 OR v < -2",
    ) / nf;
    let op = (seq3 - seq1) / 4.0; // two more comparisons, two ORs

    // Sorting: ORDER BY v materializes every row and sorts it; the scan
    // alone is subtracted. One constant: cost = n * log2(n) * c. (Fitting
    // n and n log n separately from two sizes subtracts noisy numbers and
    // came out negative.)
    let scan = median_ns(&mut s, "SELECT count(*) FROM t WHERE v < 0");
    let sorted = median_ns(&mut s, "SELECT v FROM t ORDER BY v LIMIT 1");
    let per_nlogn = (sorted - scan) / (nf * nf.log2());

    println!("rows                         {n}");
    println!("full scan, 1 condition       {seq1:7.1} ns/row  = 1.00 (the unit)");
    println!(
        "operator (one comparison)    {op:7.1} ns      = {:.3}",
        op / seq1
    );
    println!(
        "primary-key range scan       {pk:7.1} ns/row  = {:.2}",
        pk / seq1
    );
    println!(
        "secondary index, {r:>7} rows {ix:7.1} ns/row  = {:.2}",
        ix / seq1
    );
    println!(
        "secondary index, {r_small:>7} rows {ix_small:7.1} ns/row  = {:.2}",
        ix_small / seq1
    );

    println!(
        "sort, per row per log2(n)    {per_nlogn:7.1} ns      = {:.3}",
        per_nlogn / seq1
    );

    println!("\nwhich plan is faster, by selectivity of k < x (cache holds the table):");
    sweep(&mut s, n);

    // A cache much smaller than the table: every scan reads pages from the
    // file again. The difference with the warm numbers is the page cost.
    drop(s);
    let small = 64;
    let db = Database::open(
        dir.join("c.db"),
        Options {
            cache_pages: small,
            ..Options::default()
        },
    )
    .unwrap();
    let pages = {
        let tx = db.begin_read();
        let t = catalog::require_table(&tx, "t").unwrap();
        BTree::open(t.root).leaf_pages(&tx).unwrap() as f64
    };
    let mut s = Session::new(db);
    s.query("SET enable_seqscan = on").unwrap();
    s.query("SET enable_indexscan = off").unwrap();
    let seq_cold = median_ns(&mut s, "SELECT count(*) FROM t WHERE v < 0");
    let seq_miss = (seq_cold - seq1 * nf) / pages;
    s.query("SET enable_seqscan = off").unwrap();
    s.query("SET enable_indexscan = on").unwrap();
    let ix_cold = median_ns(
        &mut s,
        &format!("SELECT count(*) FROM t WHERE k >= {r} AND k < {}", 2 * r),
    ) / r as f64;
    let miss = 1.0 - small as f64 / pages;
    let random_miss = (ix_cold - ix) / miss;
    println!("\ncache {small} pages, table {pages} leaf pages:");
    println!(
        "page miss in a scan          {seq_miss:7.0} ns/page = {:.0}",
        seq_miss / seq1
    );
    println!(
        "page miss in a row lookup    {random_miss:7.0} ns/miss = {:.0}",
        random_miss / seq1
    );
    println!("\nwhich plan is faster, by selectivity (cache of {small} pages):");
    sweep(&mut s, n);
    let _ = std::fs::remove_dir_all(&dir);
}

/// For a range of selectivities: time the full scan and the index scan
/// (each forced), and say which one the planner picks on its own.
fn sweep(s: &mut Session, n: i64) {
    println!("  selectivity   full scan    index scan   faster  planner");
    for pct in [0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0] {
        let x = (n as f64 * pct / 100.0) as i64;
        let q = format!("SELECT count(*) FROM t WHERE k < {x}");
        s.query("SET enable_seqscan = on").unwrap();
        s.query("SET enable_indexscan = off").unwrap();
        let full = median_ns(s, &q) / 1e6;
        s.query("SET enable_seqscan = off").unwrap();
        s.query("SET enable_indexscan = on").unwrap();
        let index = median_ns(s, &q) / 1e6;
        s.query("SET enable_seqscan = on").unwrap();
        let plan: String = s.query(&format!("EXPLAIN {q}")).unwrap()[0]
            .rows
            .iter()
            .map(|r| r[0].to_pg_text().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ");
        let chose_index = plan.contains("Index Scan");
        let faster_index = index < full;
        println!(
            "  {pct:>8.1}%  {full:>9.2} ms  {index:>9.2} ms   {:<6}  {}{}",
            if faster_index { "index" } else { "full" },
            if chose_index { "index" } else { "full" },
            if chose_index == faster_index {
                ""
            } else {
                "  <- wrong"
            }
        );
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}
