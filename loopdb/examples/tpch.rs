//! TPC-H on loopdb (docs/loopdb/23-tpch.md).
//!
//!     cargo run --release --example tpch -- bench [sf] [runs]   # time the queries
//!     cargo run --release --example tpch -- explain [sf] [Qn] ["SET ..."]...  # plans
//!     cargo run --release --example tpch -- sql [sf]            # data as SQL (stdout)
//!     cargo run --release --example tpch -- queries             # name<TAB>query lines
//!
//! `sql` and `queries` feed tests/diff/tpch_diff.py, which loads the same
//! rows into SQLite and compares every answer.

#[path = "../tests/tpch_data/mod.rs"]
mod tpch_data;

use std::time::Instant;

use loopdb::sql::Session;
use loopdb::{Database, Options};
use tpch_data::QUERIES;

fn arg(n: usize) -> Option<String> {
    std::env::args().nth(n)
}

fn load(sf: f64) -> (Session, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("loopdb-tpch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let opts = Options {
        cache_pages: 262_144,
        ..Options::default()
    };
    let mut s = Session::new(Database::open(dir.join("h.db"), opts).unwrap());
    let t = Instant::now();
    for stmt in tpch_data::SCHEMA.iter().chain(tpch_data::INDEXES) {
        s.query(stmt).unwrap();
    }
    let data = tpch_data::generate(sf, 1);
    let lines = data.iter().find(|(n, _)| *n == "lineitem").unwrap().1.len();
    s.query("BEGIN").unwrap();
    for stmt in tpch_data::inserts(&data, 500) {
        s.query(&stmt).unwrap();
    }
    s.query("COMMIT").unwrap();
    s.query("ANALYZE").unwrap();
    eprintln!(
        "scale factor {sf}: {lines} line items, loaded and analyzed in {:.1} s",
        t.elapsed().as_secs_f64()
    );
    (s, dir)
}

/// Median of `runs` runs, in ms, and the row count.
fn time(s: &mut Session, sql: &str, runs: usize) -> (f64, usize) {
    let mut n = 0;
    let mut v: Vec<f64> = (0..runs)
        .map(|_| {
            let t = Instant::now();
            let r = s.query(sql).unwrap();
            n = r.last().unwrap().rows.len();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[runs / 2], n)
}

fn main() {
    let mode = arg(1).unwrap_or_else(|| "bench".into());
    let sf: f64 = arg(2).map(|a| a.parse().expect("sf")).unwrap_or(0.1);
    match mode.as_str() {
        "sql" => {
            for stmt in tpch_data::SCHEMA.iter().chain(tpch_data::INDEXES) {
                println!("{stmt};");
            }
            for stmt in tpch_data::inserts(&tpch_data::generate(sf, 1), 500) {
                println!("{stmt};");
            }
        }
        "queries" => {
            for (name, sql) in QUERIES {
                println!("{name}\t{sql}");
            }
            for (name, _) in tpch_data::WIDENED {
                println!("{name} widened\t{}", tpch_data::widened(name));
            }
        }
        "explain" => {
            let (mut s, dir) = load(sf);
            let only = arg(3);
            for set in std::env::args().skip(4) {
                s.query(&set).unwrap();
            }
            for (name, sql) in QUERIES {
                if only.as_deref().is_some_and(|q| q != *name) {
                    continue;
                }
                println!("--- {name}");
                for row in &s.query(&format!("EXPLAIN {sql}")).unwrap()[0].rows {
                    println!("{}", row[0].to_pg_text().unwrap());
                }
            }
            drop(s);
            let _ = std::fs::remove_dir_all(dir);
        }
        "bench" => {
            let runs: usize = arg(3).map(|a| a.parse().expect("runs")).unwrap_or(5);
            let (mut s, dir) = load(sf);
            println!(
                "| query | rows | ms (median of {runs}) | enable_vectorized = off | enable_rewrites = off |"
            );
            println!("|---|---|---|---|---|");
            let with = |s: &mut Session, set: &str, sql: &str, runs: usize| {
                s.query(&format!("SET {set} = off")).unwrap();
                let (ms, _) = time(s, sql, runs);
                s.query(&format!("SET {set} = on")).unwrap();
                ms
            };
            for (name, sql) in QUERIES {
                let (ms, n) = time(&mut s, sql, runs);
                let row = with(&mut s, "enable_vectorized", sql, runs);
                // Unfactored, Q19 is a nested loop over lineitem × part:
                // only at small scale, once.
                let rw = if *name != "Q19" || sf <= 0.005 {
                    let r = if *name == "Q19" { 1 } else { runs };
                    format!("{:.2}", with(&mut s, "enable_rewrites", sql, r))
                } else {
                    "(minutes)".into()
                };
                println!("| {name} | {n} | {ms:.2} | {row:.2} | {rw} |");
            }
            // Correlated subqueries as SubPlans (per outer value) and
            // decorrelated by hand (docs/loopdb/24 §7).
            for (name, sql) in tpch_data::DECORRELATED {
                let orig = QUERIES.iter().find(|(n, _)| n == name).unwrap().1;
                assert_eq!(s.query(orig).unwrap(), s.query(sql).unwrap(), "{name}");
                let (ms, _) = time(&mut s, sql, runs);
                println!("| {name}, decorrelated | | {ms:.2} | | |");
            }
            // Hash joins, on the queries that use them.
            for name in ["Q3", "Q5", "Q10"] {
                let sql = QUERIES.iter().find(|(n, _)| *n == name).unwrap().1;
                let ms = with(&mut s, "enable_hashjoin", sql, runs);
                println!("| {name}, enable_hashjoin = off | | {ms:.2} | | |");
            }
            drop(s);
            let _ = std::fs::remove_dir_all(dir);
        }
        other => panic!("unknown mode {other}: bench, explain, sql or queries"),
    }
}
