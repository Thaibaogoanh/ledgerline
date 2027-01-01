//! Vectorized execution against the row executor (docs/loopdb/22).
//!
//!     cargo run --release --example vector_bench [rows]
//!
//! One table shaped like TPC-H's `lineitem` (prices in cents, discount
//! and tax in percent, dates as day numbers). Each query runs with `SET
//! enable_vectorized = off` and `on`, median of five runs; both must
//! return the same rows.

use std::time::Instant;

use loopdb::sql::Session;
use loopdb::{Database, Options};

fn run(s: &mut Session, sql: &str) -> (f64, Vec<String>) {
    let mut rows = Vec::new();
    let mut v: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            let r = s.query(sql).unwrap();
            let el = t.elapsed().as_secs_f64() * 1e3;
            rows = r
                .last()
                .unwrap()
                .rows
                .iter()
                .map(|row| format!("{row:?}"))
                .collect();
            el
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[2], rows)
}

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("rows"))
        .unwrap_or(200_000);
    let dir = std::env::temp_dir().join(format!("loopdb-vector-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let opts = Options {
        cache_pages: 131_072,
        ..Options::default()
    };
    let mut s = Session::new(Database::open(dir.join("b.db"), opts).unwrap());
    s.query(
        "CREATE TABLE lineitem (id BIGINT PRIMARY KEY, quantity BIGINT NOT NULL, \
         price BIGINT NOT NULL, discount BIGINT NOT NULL, tax BIGINT NOT NULL, \
         returnflag TEXT NOT NULL, linestatus TEXT NOT NULL, shipdate BIGINT NOT NULL, \
         comment TEXT)",
    )
    .unwrap();
    let scatter = |i: i64, m: i64| (i * 7919 + 13) % m;
    s.query("BEGIN").unwrap();
    let mut i = 0;
    while i < n {
        let vals: Vec<String> = (i..(i + 500).min(n))
            .map(|i| {
                format!(
                    "({i},{},{},{},{},'{}','{}',{},'regular deposits haggle {}')",
                    1 + scatter(i, 50),
                    90_000 + scatter(i, 1_000_000),
                    scatter(i * 3, 11),
                    scatter(i * 5, 9),
                    ["A", "N", "R"][scatter(i, 3) as usize],
                    ["F", "O"][scatter(i * 7, 2) as usize],
                    scatter(i * 11, 2_500),
                    i % 1000
                )
            })
            .collect();
        s.query(&format!("INSERT INTO lineitem VALUES {}", vals.join(",")))
            .unwrap();
        i += 500;
    }
    s.query("COMMIT").unwrap();
    s.query("ANALYZE").unwrap();

    let queries = [
        (
            "Q1: GROUP BY 2 text keys, 8 aggregates",
            "SELECT returnflag, linestatus, sum(quantity), sum(price), \
             sum(price * (100 - discount)), sum(price * (100 - discount) * (100 + tax)), \
             count(quantity), count(*), min(discount), max(price) \
             FROM lineitem WHERE shipdate <= 2400 \
             GROUP BY returnflag, linestatus ORDER BY returnflag, linestatus",
        ),
        (
            "Q6: 4 range conditions, sum of a product",
            "SELECT sum(price * discount) FROM lineitem \
             WHERE shipdate >= 365 AND shipdate < 730 AND discount >= 5 \
             AND discount <= 7 AND quantity < 24",
        ),
        ("count(*), no condition", "SELECT count(*) FROM lineitem"),
        (
            "filter + project, 1% of rows",
            "SELECT id, price * quantity FROM lineitem WHERE quantity = 7 AND discount < 2",
        ),
        (
            "GROUP BY integer, 2,500 groups",
            "SELECT shipdate, count(*), sum(quantity) FROM lineitem GROUP BY shipdate",
        ),
        (
            "LIKE on text (per element)",
            "SELECT count(*) FROM lineitem WHERE comment LIKE '%haggle 99%'",
        ),
        (
            "ORDER BY ... LIMIT 10",
            "SELECT id, price FROM lineitem WHERE discount = 3 ORDER BY price DESC LIMIT 10",
        ),
    ];
    println!("{n} rows");
    println!(
        "{:<46} {:>10} {:>10} {:>8}",
        "query", "rows", "vectorized", "speedup"
    );
    for (name, sql) in queries {
        s.query("SET enable_vectorized = off").unwrap();
        let (row_ms, want) = run(&mut s, sql);
        s.query("SET enable_vectorized = on").unwrap();
        let (vec_ms, got) = run(&mut s, sql);
        assert_eq!(got, want, "{name}");
        println!(
            "{name:<46} {row_ms:>8.2}ms {vec_ms:>8.2}ms {:>7.2}x",
            row_ms / vec_ms
        );
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
