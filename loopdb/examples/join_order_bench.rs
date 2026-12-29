//! Join order: the written order against the planner's (docs/loopdb/19).
//!
//!     cargo run --release --example join_order_bench [orders] [explain]
//!
//! A small star: `items` (4 per order) → `orders` → `customers` (one per
//! ten orders, `region` 0..49), and `items` → `products` (1,000,
//! `category` 0..99). An index on every foreign key. Each query is run
//! with `join_collapse_limit = 1` (as written) and 8 (the planner's
//! order); the time is the median of five runs. Then the planning time
//! (EXPLAIN) for a chain of 2..10 tables. With `explain`, also both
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

/// The aliases in the order the plan joins them (EXPLAIN prints a join's
/// outer side first).
fn order(s: &mut Session, sql: &str) -> String {
    let r = s.query(&format!("EXPLAIN {sql}")).unwrap();
    let mut out = Vec::new();
    for row in &r.last().unwrap().rows {
        let line = row[0].to_pg_text().unwrap_or_default();
        let l = line.trim_start_matches(['-', '>', ' ']);
        if l.starts_with("Seq Scan on ") || l.starts_with("Index Scan using ") {
            if let Some((_, label)) = l.split_once(" on ") {
                let label = label.split("  ").next().unwrap_or("");
                out.push(label.rsplit(' ').next().unwrap_or("").to_string());
            }
        }
    }
    out.join(" ")
}

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("orders"))
        .unwrap_or(20_000);
    let show_plans = std::env::args().nth(2).as_deref() == Some("explain");
    let dir = std::env::temp_dir().join(format!("loopdb-join-order-{}", std::process::id()));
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

    let queries = [
        (
            "3 tables, filter written last",
            "SELECT count(*), sum(i.qty) FROM items i JOIN orders o ON o.id = i.order_id \
             JOIN customers c ON c.id = o.cust_id WHERE c.region = 3",
        ),
        (
            "4 tables, two filters written last",
            "SELECT count(*), sum(i.qty) FROM items i JOIN orders o ON o.id = i.order_id \
             JOIN customers c ON c.id = o.cust_id JOIN products p ON p.id = i.product_id \
             WHERE c.region = 3 AND p.category = 7",
        ),
        (
            "4 tables, cross product written first",
            "SELECT count(*) FROM customers c JOIN products p ON p.category = 7 \
             JOIN orders o ON o.cust_id = c.id JOIN items i ON i.order_id = o.id \
             AND i.product_id = p.id WHERE c.region = 3",
        ),
        (
            "3 tables, written well (control)",
            "SELECT count(*), sum(i.qty) FROM customers c JOIN orders o ON o.cust_id = c.id \
             JOIN items i ON i.order_id = o.id WHERE c.region = 3",
        ),
    ];
    println!(
        "orders = {n}, items = {}, customers = {customers}, products = 1000\n",
        4 * n
    );
    println!(
        "{:<40} {:>12} {:>12} {:>8}   orders (written | chosen)",
        "query", "written ms", "chosen ms", "speedup"
    );
    for (name, sql) in queries {
        q(&mut s, "SET join_collapse_limit = 1");
        let w_order = order(&mut s, sql);
        let want = s.query(sql).unwrap().last().unwrap().rows.clone();
        let w = median_ms(&mut s, sql);
        q(&mut s, "SET join_collapse_limit = 8");
        let c_order = order(&mut s, sql);
        let got = s.query(sql).unwrap().last().unwrap().rows.clone();
        assert_eq!(got, want, "{name}: different rows");
        let c = median_ms(&mut s, sql);
        if show_plans {
            for limit in [1, 8] {
                q(&mut s, &format!("SET join_collapse_limit = {limit}"));
                println!("\n-- {name}, join_collapse_limit = {limit}\nEXPLAIN {sql};");
                let r = s.query(&format!("EXPLAIN {sql}")).unwrap();
                for row in &r.last().unwrap().rows {
                    println!("{}", row[0].to_pg_text().unwrap_or_default());
                }
            }
            println!();
        }
        println!(
            "{name:<40} {w:>12.2} {c:>12.2} {:>7.1}x   {w_order} | {c_order}",
            w / c
        );
    }

    println!("\nplanning time (EXPLAIN, median of 5), chain of k tables:");
    for k in [2, 3, 4, 5, 6, 7, 8, 10] {
        let mut from = "customers t0".to_string();
        for i in 1..k {
            from += &format!(" JOIN customers t{i} ON t{i}.id = t{}.id", i - 1);
        }
        let sql = format!(
            "EXPLAIN SELECT count(*) FROM {from} WHERE t{}.region = 4",
            k - 1
        );
        println!("  k = {k:>2}: {:>8.3} ms", median_ms(&mut s, &sql));
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
