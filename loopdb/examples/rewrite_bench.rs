//! Query rewrites: the same queries without and with them (docs/loopdb/20).
//!
//!     cargo run --release --example rewrite_bench [orders] [explain]
//!
//! The star of `join_order_bench`: `items` (4 per order) → `orders` →
//! `customers` (one per ten orders, `region` 0..49), and `items` →
//! `products` (1,000). Each query runs with `SET enable_rewrites = off`
//! and `on`; the time is the median of five runs. With `explain`, both
//! plans of each query.

use std::time::Instant;

use loopdb::sql::Session;
use loopdb::{Database, Options};

fn median_ms(s: &mut Session, sql: &str) -> f64 {
    let mut v: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            s.query(sql).unwrap();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[2]
}

fn insert(s: &mut Session, table: &str, n: i64, row: impl Fn(i64) -> String) {
    s.query("BEGIN").unwrap();
    let mut i = 0;
    while i < n {
        let vals: Vec<String> = (i..(i + 500).min(n)).map(&row).collect();
        s.query(&format!("INSERT INTO {table} VALUES {}", vals.join(",")))
            .unwrap();
        i += 500;
    }
    s.query("COMMIT").unwrap();
}

fn plan(s: &mut Session, sql: &str) -> String {
    let r = s.query(&format!("EXPLAIN {sql}")).unwrap();
    let lines: Vec<String> = r
        .last()
        .unwrap()
        .rows
        .iter()
        .map(|row| row[0].to_pg_text().unwrap_or_default())
        .collect();
    lines.join("\n")
}

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("orders"))
        .unwrap_or(20_000);
    let show_plans = std::env::args().nth(2).as_deref() == Some("explain");
    let dir = std::env::temp_dir().join(format!("loopdb-rewrite-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let opts = Options {
        cache_pages: 65_536,
        ..Options::default()
    };
    let mut s = Session::new(Database::open(dir.join("b.db"), opts).unwrap());
    let q = |s: &mut Session, sql: &str| {
        s.query(sql).unwrap();
    };
    q(
        &mut s,
        "CREATE TABLE customers (id BIGINT PRIMARY KEY, region BIGINT NOT NULL, name TEXT)",
    );
    q(
        &mut s,
        "CREATE TABLE products (id BIGINT PRIMARY KEY, category BIGINT NOT NULL, name TEXT)",
    );
    q(
        &mut s,
        "CREATE TABLE orders (id BIGINT PRIMARY KEY, cust_id BIGINT NOT NULL, day BIGINT NOT NULL)",
    );
    q(
        &mut s,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, order_id BIGINT NOT NULL, \
         product_id BIGINT NOT NULL, qty BIGINT NOT NULL)",
    );
    let customers = (n / 10).max(1);
    // Multiplicative scatter so neighbouring rows point at unrelated parents.
    let scatter = |i: i64, m: i64| (i * 7919 + 13) % m;
    insert(&mut s, "customers", customers, |i| {
        format!("({i},{},'c{i}')", scatter(i, 50))
    });
    insert(&mut s, "products", 1000, |i| {
        format!("({i},{},'p{i}')", scatter(i, 100))
    });
    insert(&mut s, "orders", n, |i| {
        format!("({i},{},{})", scatter(i, customers), i % 365)
    });
    insert(&mut s, "items", 4 * n, |i| {
        format!("({i},{},{},{})", i / 4, scatter(i, 1000), 1 + i % 5)
    });
    q(&mut s, "CREATE INDEX orders_cust ON orders (cust_id)");
    q(&mut s, "CREATE INDEX items_order ON items (order_id)");
    q(&mut s, "CREATE INDEX items_product ON items (product_id)");
    q(&mut s, "ANALYZE");

    q(
        &mut s,
        "CREATE UNIQUE INDEX products_name ON products (name)",
    );
    let queries = [
        (
            "LEFT JOIN, WHERE on its table",
            "SELECT count(*), sum(i.qty) FROM items i LEFT JOIN orders o ON o.id = i.order_id \
             LEFT JOIN customers c ON c.id = o.cust_id WHERE c.region = 3",
        ),
        (
            "constant through a join key",
            "SELECT count(*), sum(i.qty) FROM orders o JOIN items i ON i.order_id = o.id \
             WHERE o.id = 4242",
        ),
        (
            "unused LEFT JOIN on a unique key",
            "SELECT count(*), sum(i.qty) FROM items i LEFT JOIN products p ON p.id = i.product_id",
        ),
        (
            "contradiction, no index",
            "SELECT count(*) FROM items i JOIN orders o ON o.id = i.order_id \
             WHERE o.day = 5 AND o.day = 6",
        ),
    ];
    println!(
        "orders = {n}, items = {}, customers = {customers}, products = 1000\n",
        4 * n
    );
    println!(
        "{:<36} {:>12} {:>12} {:>8}",
        "query", "without ms", "with ms", "speedup"
    );
    for (name, sql) in queries {
        q(&mut s, "SET enable_rewrites = off");
        let want = s.query(sql).unwrap().last().unwrap().rows.clone();
        let w = median_ms(&mut s, sql);
        let before = plan(&mut s, sql);
        q(&mut s, "SET enable_rewrites = on");
        let got = s.query(sql).unwrap().last().unwrap().rows.clone();
        assert_eq!(got, want, "{name}: different rows");
        let c = median_ms(&mut s, sql);
        println!("{name:<36} {w:>12.2} {c:>12.2} {:>7.1}x", w / c);
        if show_plans {
            println!(
                "\n-- {name}\nEXPLAIN {sql};\n-- without rewrites:\n{before}\n-- with:\n{}\n",
                plan(&mut s, sql)
            );
        }
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
