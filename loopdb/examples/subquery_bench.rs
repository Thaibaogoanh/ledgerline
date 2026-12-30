//! Subqueries as semi- and anti-joins (docs/loopdb/21).
//!
//!     cargo run --release --example subquery_bench [orders] [explain]
//!
//! `orders` → `customers` (one per ten orders, `region` 0..49), `items`
//! (4 per order) → `products` (1,000, `category` 0..99). Each subquery
//! runs three ways, median of five runs:
//!
//! * planned: the planner picks the semi-/anti-join method;
//! * per row: nested loop only, the subquery run for each outer row (an
//!   index probe that stops at the first match) — what the SQL text says;
//! * as join: the query written without a subquery, the way it had to be
//!   before (JOIN + GROUP BY, LEFT JOIN ... IS NULL).
//!
//! All three must return the same rows.

use std::time::Instant;

use loopdb::sql::Session;
use loopdb::{Database, Options};

fn run(s: &mut Session, sql: &str) -> (f64, usize) {
    let mut n = 0;
    let mut v: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            let r = s.query(sql).unwrap();
            n = r.last().unwrap().rows.len();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[2], n)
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
    let dir = std::env::temp_dir().join(format!("loopdb-subquery-{}", std::process::id()));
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
        "CREATE TABLE customers (id BIGINT PRIMARY KEY, region BIGINT NOT NULL)",
    );
    q(
        &mut s,
        "CREATE TABLE products (id BIGINT PRIMARY KEY, category BIGINT NOT NULL)",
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
    let scatter = |i: i64, m: i64| (i * 7919 + 13) % m;
    insert(&mut s, "customers", customers, |i| {
        format!("({i},{})", scatter(i, 50))
    });
    insert(&mut s, "products", 1000, |i| {
        format!("({i},{})", scatter(i, 100))
    });
    insert(&mut s, "orders", n, |i| {
        format!("({i},{},{})", scatter(i, customers), i % 365)
    });
    insert(&mut s, "items", 4 * n, |i| {
        format!("({i},{},{},{})", i / 4, scatter(i, 1000), 1 + i % 5)
    });
    q(&mut s, "CREATE INDEX orders_cust ON orders (cust_id)");
    q(&mut s, "CREATE INDEX items_order ON items (order_id)");
    q(&mut s, "ANALYZE");

    let queries = [
        (
            "EXISTS: customers who ordered on day 7",
            "SELECT c.id FROM customers c WHERE EXISTS \
             (SELECT 1 FROM orders o WHERE o.cust_id = c.id AND o.day = 7)",
            "SELECT c.id FROM customers c JOIN orders o ON o.cust_id = c.id \
             WHERE o.day = 7 GROUP BY c.id",
        ),
        (
            "EXISTS: region 3 customers with any order",
            "SELECT c.id FROM customers c WHERE c.region = 3 AND EXISTS \
             (SELECT 1 FROM orders o WHERE o.cust_id = c.id)",
            "SELECT c.id FROM customers c JOIN orders o ON o.cust_id = c.id \
             WHERE c.region = 3 GROUP BY c.id",
        ),
        (
            "NOT EXISTS: customers with no order before day 30",
            "SELECT c.id FROM customers c WHERE NOT EXISTS \
             (SELECT 1 FROM orders o WHERE o.cust_id = c.id AND o.day < 30)",
            "SELECT c.id FROM customers c LEFT JOIN orders o ON o.cust_id = c.id \
             AND o.day < 30 WHERE o.id IS NULL",
        ),
        (
            "IN: orders of region 3 customers",
            "SELECT o.id FROM orders o WHERE o.cust_id IN \
             (SELECT c.id FROM customers c WHERE c.region = 3)",
            "SELECT o.id FROM orders o JOIN customers c ON c.id = o.cust_id WHERE c.region = 3",
        ),
        (
            "NOT IN: orders without a quantity-5 item",
            "SELECT o.id FROM orders o WHERE o.id NOT IN \
             (SELECT i.order_id FROM items i WHERE i.qty = 5)",
            "SELECT o.id FROM orders o LEFT JOIN items i ON i.order_id = o.id \
             AND i.qty = 5 WHERE i.id IS NULL",
        ),
    ];
    println!("{n} orders, {customers} customers, {} items", 4 * n);
    println!(
        "{:<52} {:>10} {:>10} {:>10} {:>8}",
        "query", "planned", "per row", "as join", "rows"
    );
    for (name, sub, join) in queries {
        let (planned, rows) = run(&mut s, sub);
        let planned_plan = plan(&mut s, sub);
        for f in ["enable_hashjoin", "enable_mergejoin"] {
            q(&mut s, &format!("SET {f} = off"));
        }
        let per_row_plan = plan(&mut s, sub);
        let (per_row, rows2) = run(&mut s, sub);
        for f in ["enable_hashjoin", "enable_mergejoin"] {
            q(&mut s, &format!("SET {f} = on"));
        }
        assert_eq!(rows, rows2, "{name}");
        let as_join = if join.is_empty() {
            "-".to_string()
        } else {
            let (t, rows3) = run(&mut s, join);
            assert_eq!(rows, rows3, "{name}");
            format!("{t:.2}")
        };
        println!("{name:<52} {planned:>10.2} {per_row:>10.2} {as_join:>10} {rows:>8}");
        if show_plans {
            println!("-- planned:\n{planned_plan}\n-- per row:\n{per_row_plan}\n");
        }
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
