//! Join methods (src/sql/exec.rs, docs/loopdb/18-join-methods.md): nested
//! loop, hash and merge join return the same rows, and the planner picks
//! between them by cost.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::Session;
use loopdb::{Database, Options};

fn session(dir: &TempDir) -> Session {
    Session::new(Database::open(dir.path().join("j.db"), Options::default()).unwrap())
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

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

const METHODS: [&str; 3] = ["nestloop", "hashjoin", "mergejoin"];

/// Allow only `method` (the others get the disabled-path penalty, so a
/// join it cannot do still runs, by another method).
fn only(s: &mut Session, method: &str) {
    for m in METHODS {
        let on = if m == method { "on" } else { "off" };
        ok(s, &format!("SET enable_{m} = {on}"));
    }
}

fn all_methods(s: &mut Session) {
    for m in METHODS {
        ok(s, &format!("SET enable_{m} = on"));
    }
}

/// `o` (300 rows) and `i` (400 rows): join keys with duplicates and NULLs
/// on both sides, text keys with '' and NULL, an index on each `k`.
fn tables(s: &mut Session) {
    ok(
        s,
        "CREATE TABLE o (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT NOT NULL, s TEXT)",
    );
    ok(
        s,
        "CREATE TABLE i (id BIGINT PRIMARY KEY, k BIGINT, h BIGINT NOT NULL, s TEXT)",
    );
    let mut rng = Rng::new(3);
    let words = ["a", "b", "", "ab"];
    for (t, n) in [("o", 300), ("i", 400)] {
        let vals: Vec<String> = (0..n)
            .map(|id| {
                let k = if rng.below(10) == 0 {
                    "NULL".to_string()
                } else {
                    rng.below(50).to_string()
                };
                let txt = match rng.below(6) {
                    5 => "NULL".to_string(),
                    w => format!("'{}'", words[w as usize % 4]),
                };
                format!("({id}, {k}, {}, {txt})", rng.below(7))
            })
            .collect();
        ok(s, &format!("INSERT INTO {t} VALUES {}", vals.join(",")));
    }
    ok(s, "CREATE INDEX o_k ON o (k)");
    ok(s, "CREATE INDEX i_k ON i (k)");
    ok(s, "ANALYZE");
}

/// Which join method the top join of `plan` uses.
fn method_of(plan: &str) -> &'static str {
    for line in plan.lines() {
        let l = line.trim_start_matches(['-', '>', ' ']);
        for (prefix, m) in [
            ("Hash", "hashjoin"),
            ("Merge", "mergejoin"),
            ("Nested Loop", "nestloop"),
        ] {
            if l.starts_with(prefix) && l.contains(if m == "nestloop" { "Loop" } else { "Join" }) {
                return m;
            }
        }
    }
    panic!("no join in\n{plan}")
}

/// Every query, run with each method forced, returns the same rows (as
/// a multiset; ordered queries in order). And each method really ran
/// somewhere, or this would prove nothing about it.
#[test]
fn every_join_method_returns_the_same_rows() {
    let dir = TempDir::new("joins-same");
    let mut s = session(&dir);
    tables(&mut s);
    let queries = [
        // One key, duplicates and NULLs on both sides.
        ("SELECT o.id, i.id FROM o JOIN i ON i.k = o.k", false),
        // Two keys.
        ("SELECT o.id, i.id FROM o JOIN i ON i.k = o.k AND i.h = o.g", false),
        // Text keys ('' is a value, NULL is not).
        ("SELECT o.id, i.id FROM o JOIN i ON i.s = o.s", false),
        // A key plus a condition that needs both rows.
        ("SELECT o.id, i.id FROM o JOIN i ON i.k = o.k AND i.id < o.id", false),
        // WHERE on the inner table: applied while building.
        ("SELECT o.id, i.id FROM o JOIN i ON i.k = o.k WHERE i.h = 3", false),
        // LEFT JOIN: an extra ON condition (no match: NULL row), a WHERE
        // on the inner side (after null-extension), NULL outer keys.
        (
            "SELECT o.id, i.id FROM o LEFT JOIN i ON i.k = o.k AND i.h > 2 \
             WHERE i.id IS NULL OR i.id > 100",
            false,
        ),
        // Keys from two different outer tables.
        (
            "SELECT o.id, i.id, p.id FROM o JOIN i ON i.k = o.k JOIN o p ON p.g = i.h AND p.s = o.s",
            false,
        ),
        // Ordered, stops early.
        (
            "SELECT o.id, i.id FROM o JOIN i ON i.k = o.id ORDER BY o.id, i.id LIMIT 7",
            true,
        ),
        // The key fixed by a constant.
        ("SELECT o.id, i.id FROM o JOIN i ON i.k = o.k WHERE o.k = 5", false),
    ];
    let mut ran = std::collections::BTreeSet::new();
    for (q, ordered) in queries {
        let mut want: Option<Vec<Vec<String>>> = None;
        for m in METHODS {
            only(&mut s, m);
            ran.insert(method_of(&explain(&mut s, q)));
            let mut got = rows(&mut s, q);
            if !ordered {
                got.sort();
            }
            match &want {
                None => want = Some(got),
                Some(w) => assert_eq!(&got, w, "{q} with only {m}:\n{}", explain(&mut s, q)),
            }
        }
        assert!(
            !want.unwrap().is_empty() || q.contains("o.k = 5"),
            "{q}: no rows"
        );
    }
    assert_eq!(ran.len(), 3, "methods that ran: {ran:?}");
}

/// A merge join can read the first table through an index in key order
/// ("interesting order"), and needs no sort when the inner scan is in key
/// order too: two tables joined on their primary keys.
#[test]
fn merge_join_uses_existing_order() {
    let dir = TempDir::new("joins-merge");
    let mut s = session(&dir);
    tables(&mut s);
    only(&mut s, "mergejoin");
    let p = explain(&mut s, "SELECT o.id, i.id FROM o JOIN i ON i.k = o.k");
    assert!(
        p.contains("Merge Join") && p.contains("Index Scan using o_k"),
        "{p}"
    );
    assert!(p.contains("Sort  (key: i.k)"), "{p}");
    // A column fixed by `=` is in order too: every row has the same value.
    // With a parameter: a constant would fix `i.k` as well (equivalence
    // classes, docs/loopdb/20) and leave no join key.
    let r = s
        .query_with(
            "EXPLAIN SELECT o.id, i.id FROM o JOIN i ON i.k = o.k WHERE o.k = $1",
            &[loopdb::sql::Value::Int(5)],
        )
        .unwrap();
    let p: Vec<String> = r[0]
        .rows
        .iter()
        .map(|r| r[0].to_pg_text().unwrap())
        .collect();
    let p = p.join("\n");
    assert!(
        p.starts_with("Merge Join") && p.contains("(cond: k = $1)"),
        "{p}"
    );
    let p = explain(
        &mut s,
        "SELECT o.id, i.id FROM o JOIN i ON i.k = o.k WHERE o.k = 5",
    );
    assert!(
        p.contains("Index Scan using o_k on o  (cond: k = 5)")
            && p.contains("Index Scan using i_k on i  (cond: k = 5)"),
        "{p}"
    );
    all_methods(&mut s);
    let p = explain(&mut s, "SELECT o.id, i.h FROM o JOIN i ON i.id = o.id");
    assert!(p.contains("Merge Join") && !p.contains("Sort"), "{p}");
}

/// The planner's choice: a few outer rows go through the inner table's
/// index; a whole table joined on a column with no index and no order is
/// hashed.
#[test]
fn the_planner_picks_by_cost() {
    let dir = TempDir::new("joins-pick");
    let mut s = session(&dir);
    tables(&mut s);
    let p = explain(
        &mut s,
        "SELECT o.id, i.id FROM o JOIN i ON i.k = o.k WHERE o.id < 3",
    );
    assert!(
        p.starts_with("Nested Loop") && p.contains("Index Scan using i_k"),
        "{p}"
    );
    let p = explain(&mut s, "SELECT o.id, i.id FROM o JOIN i ON i.h = o.g");
    assert!(p.starts_with("Hash Join"), "{p}");
    // Disabled methods are a penalty, not a ban: with every method off,
    // the query still runs.
    for m in METHODS {
        ok(&mut s, &format!("SET enable_{m} = off"));
    }
    let n = rows(&mut s, "SELECT count(*) FROM o JOIN i ON i.h = o.g");
    all_methods(&mut s);
    assert_eq!(
        n,
        rows(&mut s, "SELECT count(*) FROM o JOIN i ON i.h = o.g")
    );
}

/// Join keys must have the same type on both sides: `Value` equality is
/// SQL `=` only then. Other equalities stay join conditions of a nested
/// loop.
#[test]
fn keys_of_different_types_are_not_hashed() {
    let dir = TempDir::new("joins-types");
    let mut s = session(&dir);
    ok(&mut s, "CREATE TABLE a (id BIGINT PRIMARY KEY, t TEXT)");
    ok(&mut s, "CREATE TABLE b (id BIGINT PRIMARY KEY, n BIGINT)");
    ok(&mut s, "INSERT INTO a VALUES (1, '1'), (2, '2')");
    ok(&mut s, "INSERT INTO b VALUES (1, 1), (2, 3)");
    only(&mut s, "hashjoin");
    let q = "SELECT a.id, b.id FROM a JOIN b ON b.n = a.t";
    let p = explain(&mut s, q);
    assert!(p.starts_with("Nested Loop"), "{p}");
}
