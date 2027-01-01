//! TPC-H (docs/loopdb/23-tpch.md): 10 of the 22 queries on generated
//! data. Each query must give the same answer under every planner and
//! executor setting; Q1, Q6 and Q12 are also checked against answers
//! worked out in Rust from the generated rows; the plans must use what
//! the earlier milestones built (hash joins, semi/anti joins, OR
//! factoring, the vectorized executor, the join order search).

mod common;
mod tpch_data;

use std::collections::BTreeMap;

use common::TempDir;
use loopdb::sql::{Session, Value};
use loopdb::{Database, Options};
use tpch_data::{l, QUERIES};

const SF: f64 = 0.005;

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

#[track_caller]
fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.into_iter().last().unwrap().rows
}

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].to_pg_text().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every planner setting back to its default.
fn reset(s: &mut Session) {
    for name in [
        "enable_rewrites",
        "enable_vectorized",
        "enable_hashjoin",
        "enable_mergejoin",
        "enable_nestloop",
    ] {
        ok(s, &format!("SET {name} = on"));
    }
    ok(s, "SET join_collapse_limit = 8");
}

fn query(name: &str) -> &'static str {
    QUERIES.iter().find(|(n, _)| *n == name).unwrap().1
}

/// Every table's rows, as `tpch_data::generate` returns them.
type Tables = Vec<(&'static str, Vec<Vec<Value>>)>;

fn load(dir: &TempDir) -> (Session, Tables) {
    let mut s = Session::new(Database::open(dir.path().join("h.db"), Options::default()).unwrap());
    for stmt in tpch_data::SCHEMA.iter().chain(tpch_data::INDEXES) {
        ok(&mut s, stmt);
    }
    let data = tpch_data::generate(SF, 1);
    ok(&mut s, "BEGIN");
    for stmt in tpch_data::inserts(&data, 500) {
        ok(&mut s, &stmt);
    }
    ok(&mut s, "COMMIT");
    ok(&mut s, "ANALYZE");
    (s, data)
}

fn table<'a>(data: &'a [(&str, Vec<Vec<Value>>)], name: &str) -> &'a [Vec<Value>] {
    &data.iter().find(|(n, _)| *n == name).unwrap().1
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        other => panic!("{other:?}"),
    }
}

fn text(v: &Value) -> &str {
    match v {
        Value::Text(s) => s,
        other => panic!("{other:?}"),
    }
}

#[test]
fn tpch() {
    let dir = TempDir::new("tpch");
    let (mut s, data) = load(&dir);
    let lineitem = table(&data, "lineitem");
    assert!(lineitem.len() > 20_000, "{}", lineitem.len());

    // 1. Every query runs and has rows, and every setting gives the same
    //    rows in the same order (each query has a total ORDER BY).
    let settings: &[&[&str]] = &[
        &["SET enable_rewrites = off"],
        &["SET enable_vectorized = off"],
        &["SET enable_hashjoin = off", "SET enable_mergejoin = off"],
        &["SET enable_hashjoin = off", "SET enable_nestloop = off"],
        &["SET join_collapse_limit = 1"],
    ];
    let mut answers = BTreeMap::new();
    for (name, sql) in QUERIES {
        let want = rows(&mut s, sql);
        assert!(!want.is_empty(), "{name} has no rows");
        for set in settings {
            // Unfactored, Q19 is a nested loop over lineitem × part: 77 s
            // here (docs/loopdb/23 §5). Its answer is checked below.
            if *name == "Q19" && set[0] == "SET enable_rewrites = off" {
                continue;
            }
            for stmt in *set {
                ok(&mut s, stmt);
            }
            let got = rows(&mut s, sql);
            reset(&mut s);
            assert_eq!(got, want, "{name} with {set:?}");
        }
        answers.insert(*name, want);
    }

    // 2. Answers worked out from the generated rows.
    // Q1: per (returnflag, linestatus), over l_shipdate <= 1998-09-02.
    let mut q1: BTreeMap<(String, String), [i64; 5]> = BTreeMap::new();
    for r in lineitem
        .iter()
        .filter(|r| text(&r[l::SHIPDATE]) <= "1998-09-02")
    {
        let key = (
            text(&r[l::RETURNFLAG]).to_string(),
            text(&r[l::LINESTATUS]).to_string(),
        );
        let (q, p, d, t) = (
            int(&r[l::QUANTITY]),
            int(&r[l::EXTENDEDPRICE]),
            int(&r[l::DISCOUNT]),
            int(&r[l::TAX]),
        );
        let a = q1.entry(key).or_default();
        a[0] += q;
        a[1] += p;
        a[2] += p * (100 - d);
        a[3] += p * (100 - d) * (100 + t);
        a[4] += 1;
    }
    let got = &answers["Q1"];
    assert_eq!(got.len(), q1.len());
    assert_eq!(q1.len(), 4, "A/F, N/F, N/O, R/F");
    for (row, ((flag, status), a)) in got.iter().zip(&q1) {
        assert_eq!(
            (text(&row[0]), text(&row[1])),
            (flag.as_str(), status.as_str())
        );
        let sums: Vec<i64> = row[2..6].iter().map(int).collect();
        assert_eq!(sums, a[..4]);
        assert_eq!(int(&row[6]), a[0] * 100 / a[4]);
        assert_eq!(int(&row[9]), a[4]);
    }
    // Q6.
    let q6: i64 = lineitem
        .iter()
        .filter(|r| {
            let d = text(&r[l::SHIPDATE]);
            ("1994-01-01".."1995-01-01").contains(&d)
                && (5..=7).contains(&int(&r[l::DISCOUNT]))
                && int(&r[l::QUANTITY]) < 24
        })
        .map(|r| int(&r[l::EXTENDEDPRICE]) * int(&r[l::DISCOUNT]))
        .sum();
    assert_eq!(answers["Q6"], vec![vec![Value::Int(q6)]]);
    // Q12: a join with orders, counted by priority.
    let priority: BTreeMap<i64, &str> = table(&data, "orders")
        .iter()
        .map(|o| (int(&o[0]), text(&o[5])))
        .collect();
    let mut q12: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for r in lineitem {
        let (ship, commit, receipt) = (
            text(&r[l::SHIPDATE]),
            text(&r[l::COMMITDATE]),
            text(&r[l::RECEIPTDATE]),
        );
        let mode = text(&r[l::SHIPMODE]);
        if (mode == "MAIL" || mode == "SHIP")
            && commit < receipt
            && ship < commit
            && ("1994-01-01".."1995-01-01").contains(&receipt)
        {
            let high = matches!(priority[&int(&r[l::ORDERKEY])], "1-URGENT" | "2-HIGH");
            let e = q12.entry(mode).or_default();
            if high {
                e.0 += 1;
            } else {
                e.1 += 1;
            }
        }
    }
    let want: Vec<Vec<Value>> = q12
        .iter()
        .map(|(m, (h, lo))| vec![Value::Text(m.to_string()), Value::Int(*h), Value::Int(*lo)])
        .collect();
    assert_eq!(answers["Q12"], want);
    // Q19: three (brand, containers, quantity, size) branches. So few
    // lines match at this scale (about 0.1 expected) that the official
    // query sums nothing; a widened copy (brand prefixes, larger sizes,
    // the shipmode that exists) checks the same shape on real matches.
    let part: BTreeMap<i64, &[Value]> = table(&data, "part")
        .iter()
        .map(|p| (int(&p[0]), p.as_slice()))
        .collect();
    let wide = query("Q19")
        .replace("p_brand = 'Brand#12'", "p_brand LIKE 'Brand#1%'")
        .replace("p_brand = 'Brand#23'", "p_brand LIKE 'Brand#2%'")
        .replace("p_brand = 'Brand#34'", "p_brand LIKE 'Brand#3%'")
        .replace("p_size BETWEEN 1 AND 5", "p_size BETWEEN 1 AND 25")
        .replace("p_size BETWEEN 1 AND 10", "p_size BETWEEN 1 AND 30")
        .replace("p_size BETWEEN 1 AND 15", "p_size BETWEEN 1 AND 35")
        .replace("'AIR', 'AIR REG'", "'AIR', 'REG AIR'");
    assert_ne!(wide, query("Q19"));
    let got_wide = rows(&mut s, &wide);
    let containers = [
        ["SM CASE", "SM BOX", "SM PACK", "SM PKG"],
        ["MED BAG", "MED BOX", "MED PKG", "MED PACK"],
        ["LG CASE", "LG BOX", "LG PACK", "LG PKG"],
    ];
    let q19 = |brands: [&str; 3], sizes: [i64; 3], modes: [&str; 2]| {
        let (mut sum, mut matched) = (0, 0);
        for r in lineitem {
            let p = part[&int(&r[l::PARTKEY])];
            let (brand, container, size) = (text(&p[3]), text(&p[6]), int(&p[5]));
            let qty = int(&r[l::QUANTITY]);
            let hit = (0..3).any(|k| {
                let q = [1, 10, 20][k];
                brand.starts_with(brands[k])
                    && containers[k].contains(&container)
                    && (q..=q + 10).contains(&qty)
                    && (1..=sizes[k]).contains(&size)
            });
            if hit
                && modes.contains(&text(&r[l::SHIPMODE]))
                && text(&r[l::SHIPINSTRUCT]) == "DELIVER IN PERSON"
            {
                matched += 1;
                sum += int(&r[l::EXTENDEDPRICE]) * (100 - int(&r[l::DISCOUNT]));
            }
        }
        let v = if matched == 0 {
            Value::Null
        } else {
            Value::Int(sum)
        };
        (vec![vec![v]], matched)
    };
    let (want, _) = q19(
        ["Brand#12", "Brand#23", "Brand#34"],
        [5, 10, 15],
        ["AIR", "AIR REG"],
    );
    assert_eq!(answers["Q19"], want);
    let (want, matched) = q19(
        ["Brand#1", "Brand#2", "Brand#3"],
        [25, 30, 35],
        ["AIR", "REG AIR"],
    );
    assert!(matched >= 5, "widened Q19 matches {matched} lines");
    assert_eq!(got_wide, want);
    let plan = explain(&mut s, &wide);
    assert!(
        !plan.contains("p_partkey = l_partkey AND"),
        "widened Q19\n{plan}"
    );

    // 3. The plans use what M1–M7 built.
    let plan = explain(&mut s, query("Q1"));
    assert!(plan.contains("vectorized"), "Q1\n{plan}");
    let plan = explain(&mut s, query("Q6"));
    assert!(plan.contains("vectorized"), "Q6\n{plan}");
    // Q19: the join condition is inside each branch of the OR; factored
    // out, it drives a join on the key instead of a nested loop over
    // lineitem × part. The branches' conditions on part alone, OR-ed,
    // filter part down to a few rows first (implied filter), and those
    // find their lines through the index, as SQLite does.
    let plan = explain(&mut s, query("Q19"));
    assert!(!plan.contains("p_partkey = l_partkey AND"), "Q19\n{plan}");
    let scans: Vec<&str> = plan.lines().filter(|l| l.contains(" Scan ")).collect();
    assert!(scans[0].contains("Seq Scan on part"), "Q19\n{plan}");
    assert!(
        scans[1].contains("Index Scan using lineitem_part"),
        "Q19\n{plan}"
    );
    ok(&mut s, "SET enable_rewrites = off");
    let before = explain(&mut s, query("Q19"));
    reset(&mut s);
    assert!(
        before.contains("Nested Loop") && !before.contains("Hash Join"),
        "Q19 unfactored\n{before}"
    );
    let plan = explain(&mut s, query("Q4"));
    assert!(plan.contains("Semi Join"), "Q4\n{plan}");
    let plan = explain(&mut s, query("Q21"));
    assert!(
        plan.contains("Semi Join") && plan.contains("Anti Join"),
        "Q21\n{plan}"
    );
    // Q5 is written customer, orders, lineitem, supplier, nation, region:
    // the search starts from the small, filtered end instead.
    let plan = explain(&mut s, query("Q5"));
    let first = plan
        .lines()
        .find(|l| l.contains(" Scan "))
        .unwrap_or_default();
    assert!(!first.contains("customer"), "Q5\n{plan}");
    assert!(plan.contains("Hash Join"), "Q5\n{plan}");
}
