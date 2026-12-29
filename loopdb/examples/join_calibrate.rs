//! Measure the join constants of the cost model (docs/loopdb/18).
//!
//!     cargo run --release --example join_calibrate [big_rows]
//!
//! Two tables: `big` (n rows) and `small` (n/10), both
//! `(id PRIMARY KEY, k NOT NULL, v, pad)`, all in the cache. Then:
//!
//! - Hash joins, forced, in three shapes. The work beyond scanning both
//!   tables is `build_rows × B + probe_rows × P + matches × M`, so three
//!   shapes with different (build, probe, matches) give B, P and M:
//!   1. build `small`, probe with `big`;
//!   2. build `big`, probe with `small`;
//!   3. `small` with itself on a column where each value appears 20 times
//!      (many matches per probe).
//! - A merge join with the first table in key order and the other sorted:
//!   beyond the scans, the sort and the matches it is
//!   `(rows of both) × MERGE_STEP`.
//! - Each method, forced, against the planner's choice, at several outer
//!   sizes (the nested loop through an index on the inner key).
//!
//! Every time is the median of five runs, also given in the planner's
//! unit: one full-scan row (counted, `count(*)`).

use std::time::Instant;

use loopdb::sql::cost;
use loopdb::sql::Session;
use loopdb::{Database, Options};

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

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// `table` with n rows: `k` a permutation of 0..n, `v = id % groups`.
fn load(s: &mut Session, table: &str, n: i64, groups: i64) {
    s.query(&format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, v BIGINT, pad TEXT)"
    ))
    .unwrap();
    let mut mult: i64 = 2_654_435_761 % n;
    while gcd(mult, n) != 1 {
        mult += 1;
    }
    s.query("BEGIN").unwrap();
    let mut i = 0;
    while i < n {
        let mut sql = format!("INSERT INTO {table} VALUES ");
        for j in i..(i + 500).min(n) {
            if j > i {
                sql.push(',');
            }
            let k = (j as i128 * mult as i128 % n as i128) as i64;
            sql.push_str(&format!("({j},{k},{},'pad-{:032}')", j % groups, j));
        }
        s.query(&sql).unwrap();
        i += 500;
    }
    s.query("COMMIT").unwrap();
    s.query(&format!("ANALYZE {table}")).unwrap();
}

/// Only `method` may join (nested loop, hash or merge).
fn only(s: &mut Session, method: &str) {
    for m in ["nestloop", "hashjoin", "mergejoin"] {
        let on = if m == method { "on" } else { "off" };
        s.query(&format!("SET enable_{m} = {on}")).unwrap();
    }
}

/// Solve a 3×3 linear system by Cramer's rule.
fn solve(a: [[f64; 3]; 3], b: [f64; 3]) -> [f64; 3] {
    let det = |m: [[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(a);
    let mut x = [0.0; 3];
    for (c, xc) in x.iter_mut().enumerate() {
        let mut m = a;
        for r in 0..3 {
            m[r][c] = b[r];
        }
        *xc = det(m) / d;
    }
    x
}

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().unwrap())
        .unwrap_or(200_000);
    let ns = n / 10;
    let dir = std::env::temp_dir().join(format!("loopdb-join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A cache that holds both tables: the join constants are CPU work.
    let opts = Options {
        cache_pages: 65_536,
        ..Options::default()
    };
    let db = Database::open(dir.join("j.db"), opts).unwrap();
    let mut s = Session::new(db);
    let t0 = Instant::now();
    load(&mut s, "big", n, 1000);
    // small.k: distinct values below n, so `big.id = small.k` matches once.
    load(&mut s, "small", ns, ns / 20);
    s.query("UPDATE small SET k = k * 10").unwrap();
    s.query("ANALYZE small").unwrap();
    eprintln!(
        "loaded {n} + {ns} rows in {:.1} s",
        t0.elapsed().as_secs_f64()
    );

    let (nb, nsf) = (n as f64, ns as f64);
    let scan_big = median_ns(&mut s, "SELECT count(*) FROM big");
    let scan_small = median_ns(&mut s, "SELECT count(*) FROM small");
    let unit = scan_big / nb;
    println!("unit (one counted full-scan row): {unit:.0} ns");

    only(&mut s, "hashjoin");
    // 1. build small (n/10), probe n, n/10 matches.
    let h1 = median_ns(
        &mut s,
        "SELECT count(*) FROM big b JOIN small s ON s.k = b.id",
    );
    // 2. build big, probe n/10, n/10 matches.
    let h2 = median_ns(
        &mut s,
        "SELECT count(*) FROM small s JOIN big b ON b.id = s.k",
    );
    // 3. small with itself on v: each value 20 times, 20 matches a probe.
    let h3 = median_ns(
        &mut s,
        "SELECT count(*) FROM small a JOIN small c ON c.v = a.v",
    );
    let m3 = nsf * 20.0;
    let to_units = |t: f64| t / unit;
    let [b, p, m] = solve(
        [[nsf, nb, nsf], [nb, nsf, nsf], [nsf, nsf, m3]],
        [
            to_units(h1 - scan_big - scan_small),
            to_units(h2 - scan_big - scan_small),
            to_units(h3 - 2.0 * scan_small),
        ],
    );
    // count(*) adds OPERATOR per joined row: not part of MATCH_ROW.
    let m_row = m - cost::OPERATOR;
    println!(
        "hash: build {b:.2}, probe {p:.2}, match {m:.2} (minus count(*): {m_row:.2}) units/row  \
         [model: {}, {}, {}]",
        cost::HASH_BUILD,
        cost::HASH_PROBE,
        cost::MATCH_ROW
    );
    for (name, t) in [
        ("1 build small", h1),
        ("2 build big", h2),
        ("3 self, 20x", h3),
    ] {
        println!("  {name}: {:.1} ms", t / 1e6);
    }

    only(&mut s, "mergejoin");
    // big in primary-key order, small sorted on k; n/10 matches.
    let mj = median_ns(
        &mut s,
        "SELECT count(*) FROM big b JOIN small s ON s.k = b.id",
    );
    let sort = nsf * nsf.log2() * cost::SORT;
    let step = (to_units(mj - scan_big - scan_small) - sort - nsf * m) / (nb + 2.0 * nsf);
    println!(
        "merge: {:.1} ms, step {step:.2} units/row  [model: {}]",
        mj / 1e6,
        cost::MERGE_STEP
    );

    // The planner's choice against each forced method, by outer size. An
    // index on small.k gives the nested loop one lookup per outer row
    // (without it, it would scan small once per outer row).
    s.query("CREATE INDEX small_k ON small (k)").unwrap();
    s.query("ANALYZE small").unwrap();
    println!("\nouter rows | nested loop | hash | merge | planner picks | its time");
    for outer in [10, 100, 1_000, 10_000, n] {
        let q =
            format!("SELECT count(*) FROM big b JOIN small s ON s.k = b.id WHERE b.id < {outer}");
        let mut row = format!("{outer:>10}");
        for m in ["nestloop", "hashjoin", "mergejoin"] {
            only(&mut s, m);
            row += &format!(" | {:>8.2} ms", median_ns(&mut s, &q) / 1e6);
        }
        for m in ["nestloop", "hashjoin", "mergejoin"] {
            s.query(&format!("SET enable_{m} = on")).unwrap();
        }
        let plan = s.query(&format!("EXPLAIN {q}")).unwrap();
        let plan = &plan.last().unwrap().rows;
        let picked = plan
            .iter()
            .map(|r| r[0].to_pg_text().unwrap_or_default())
            .find(|l| l.contains("Join") || l.contains("Nested Loop"))
            .unwrap_or_default();
        let picked = picked.trim_start_matches(['-', '>', ' ']);
        let picked = picked.split("  ").next().unwrap_or("").to_string();
        row += &format!(" | {picked} | {:.2} ms", median_ns(&mut s, &q) / 1e6);
        println!("{row}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
