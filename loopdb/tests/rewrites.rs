//! Query rewrites (src/sql/rewrite.rs, docs/loopdb/20-rewrites.md): each
//! shows up in the plan, and no rewrite changes a result.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::Session;
use loopdb::{Database, Options};

fn session(dir: &TempDir) -> Session {
    Session::new(Database::open(dir.path().join("r.db"), Options::default()).unwrap())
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

fn sorted(mut v: Vec<Vec<String>>) -> Vec<Vec<String>> {
    v.sort();
    v
}

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The same rows with and without the rewrites.
#[track_caller]
fn same_rows(s: &mut Session, q: &str) -> Vec<Vec<String>> {
    let with = sorted(rows(s, q));
    ok(s, "SET enable_rewrites = off");
    let without = sorted(rows(s, q));
    ok(s, "SET enable_rewrites = on");
    assert_eq!(with, without, "{q}");
    with
}

/// `c` (100 rows, `tag` 0..9), `a` (400 rows, `c_id` → c with some
/// NULLs, `k` 0..19), `b` (800 rows, `a_id` → a, some NULLs).
fn tables(s: &mut Session) {
    ok(
        s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, tag BIGINT NOT NULL, name TEXT)",
    );
    ok(
        s,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, c_id BIGINT, k BIGINT NOT NULL)",
    );
    ok(
        s,
        "CREATE TABLE b (id BIGINT PRIMARY KEY, a_id BIGINT, v BIGINT)",
    );
    let mut rng = Rng::new(20);
    let vals: Vec<String> = (0..100)
        .map(|i| format!("({i}, {}, 'c{i}')", i % 10))
        .collect();
    ok(s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..400)
        .map(|i| {
            let c = if rng.below(10) == 0 {
                "NULL".to_string()
            } else {
                rng.below(120).to_string() // some point past c: no match
            };
            format!("({i}, {c}, {})", rng.below(20))
        })
        .collect();
    ok(s, &format!("INSERT INTO a VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..800)
        .map(|i| {
            let a = if rng.below(10) == 0 {
                "NULL".to_string()
            } else {
                rng.below(500).to_string()
            };
            let v = if rng.below(5) == 0 {
                "NULL".to_string()
            } else {
                rng.below(50).to_string()
            };
            format!("({i}, {a}, {v})")
        })
        .collect();
    ok(s, &format!("INSERT INTO b VALUES {}", vals.join(",")));
    ok(s, "CREATE INDEX a_c ON a (c_id)");
    ok(s, "CREATE INDEX a_k ON a (k)");
    ok(s, "CREATE INDEX b_a ON b (a_id)");
    ok(s, "CREATE UNIQUE INDEX c_name ON c (name)");
    ok(s, "ANALYZE");
}

#[test]
fn constants_are_folded() {
    let dir = TempDir::new("rw-fold");
    let mut s = session(&dir);
    tables(&mut s);
    let p = explain(
        &mut s,
        "SELECT id FROM a WHERE k = 2 * 3 + 1 AND (TRUE OR k > 1)",
    );
    assert!(p.contains("(cond: k = 7)") && !p.contains("TRUE"), "{p}");
    // FALSE OR x is x.
    let q = "SELECT id FROM a WHERE (1 = 0 OR k = 4) AND (k = 4 OR 2 < 1)";
    assert!(explain(&mut s, q).contains("(cond: k = 4)"));
    assert!(!same_rows(&mut s, q).is_empty());
    // FALSE AND x is FALSE even when x is NULL.
    same_rows(
        &mut s,
        "SELECT id FROM a WHERE c_id > 5 AND NOT (FALSE AND c_id IS NULL)",
    );
    // A subexpression that fails stays as written: the error comes when
    // a row reaches it, as without the rewrite.
    assert!(s.query("SELECT k = 1 / 0 FROM a").is_err());
}

#[test]
fn conditions_on_no_column_run_once() {
    let dir = TempDir::new("rw-once");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id WHERE 1 = 0";
    let p = explain(&mut s, q);
    assert!(p.contains("One-Time Filter: FALSE"), "{p}");
    assert!(same_rows(&mut s, q).is_empty());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM a WHERE 2 < 1"), [["0"]]);
    // A parameter is a one-time filter too.
    let r = s
        .query_with(
            "SELECT count(*) FROM a JOIN c ON c.id = a.c_id WHERE $1",
            &[loopdb::sql::Value::Bool(false)],
        )
        .unwrap();
    assert_eq!(r[0].rows[0][0].to_pg_text().unwrap(), "0");
    // LEFT JOIN ... ON FALSE: no matches, not no rows.
    let q = "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id AND 1 = 0";
    let got = same_rows(&mut s, q);
    assert_eq!(got.len(), 400);
    assert!(got.iter().all(|r| r[1] == "NULL"));
}

#[test]
fn outer_joins_become_inner_when_where_rejects_nulls() {
    let dir = TempDir::new("rw-outer");
    let mut s = session(&dir);
    tables(&mut s);
    // Rejects a NULL `c`: inner, and then reordered (c first, tag = 3).
    for q in [
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.tag = 3",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.tag + 1 = 4 AND a.k < 15",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.name IS NOT NULL AND c.tag = 3",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE (c.tag = 3 OR c.tag = 4)",
    ] {
        let p = explain(&mut s, q);
        assert!(!p.contains("Left"), "{q}\n{p}");
        assert!(!same_rows(&mut s, q).is_empty(), "{q}");
    }
    // Keeps NULL-extended rows: stays LEFT.
    for q in [
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.id IS NULL",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE coalesce(c.tag, 3) = 3",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.tag = 3 OR a.k = 1",
        "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE NOT (c.tag IS NOT NULL)",
    ] {
        let p = explain(&mut s, q);
        assert!(p.contains("Left"), "{q}\n{p}");
        assert!(same_rows(&mut s, q).iter().any(|r| r[1] == "NULL"), "{q}");
    }
    // A later inner join's ON rejects too, and a chain: both inner.
    let q = "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id \
             LEFT JOIN c ON c.id = a.c_id AND c.tag = b.v WHERE c.tag = 2";
    let p = explain(&mut s, q);
    assert!(!p.contains("Left"), "{p}");
    same_rows(&mut s, q);
    let q = "SELECT a.id, c.id, b.id FROM a LEFT JOIN c ON c.id = a.c_id JOIN b ON b.v = c.tag";
    let p = explain(&mut s, q);
    assert!(!p.contains("Left"), "{p}");
    same_rows(&mut s, q);
}

#[test]
fn equivalence_classes_spread_constants() {
    let dir = TempDir::new("rw-eq");
    let mut s = session(&dir);
    tables(&mut s);
    // `a.c_id = c.id AND c.id = 7`: both tables by their index on 7.
    let q = "SELECT a.id, c.name FROM a JOIN c ON c.id = a.c_id WHERE c.id = 7";
    let p = explain(&mut s, q);
    assert!(
        p.contains("Index Scan using a_c on a  (cond: c_id = 7)")
            && p.contains("Index Scan using c_pkey on c  (cond: id = 7)"),
        "{p}"
    );
    assert!(!same_rows(&mut s, q).is_empty());
    // Through a chain of three tables.
    let q = "SELECT b.id FROM b JOIN a ON a.id = b.a_id JOIN c ON c.id = a.id WHERE b.a_id = 9";
    let p = explain(&mut s, q);
    for cond in ["(cond: a_id = 9)", "(cond: id = 9)"] {
        assert!(p.contains(cond), "{cond}\n{p}");
    }
    same_rows(&mut s, q);
    // Two constants in one class: no row can match.
    let q = "SELECT a.id FROM a JOIN c ON c.id = a.c_id WHERE a.c_id = 3 AND c.id = 4";
    let p = explain(&mut s, q);
    assert!(p.contains("One-Time Filter: FALSE"), "{p}");
    assert!(same_rows(&mut s, q).is_empty());
    // Not through a LEFT JOIN that stays LEFT: `c.id = 5` is in ON.
    let q = "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.c_id AND c.id = 5 WHERE a.c_id < 50";
    let got = same_rows(&mut s, q);
    assert!(got.iter().any(|r| r[1] == "NULL") && got.iter().any(|r| r[1] == "5"));
}

#[test]
fn unused_left_joins_on_a_unique_key_are_removed() {
    let dir = TempDir::new("rw-remove");
    let mut s = session(&dir);
    tables(&mut s);
    // By the primary key, and by a unique index.
    for q in [
        "SELECT a.id, a.k FROM a LEFT JOIN c ON c.id = a.c_id",
        "SELECT a.id FROM a LEFT JOIN c ON c.name = 'c' || a.k AND c.tag > 2",
        "SELECT a.k, count(*) FROM a LEFT JOIN c ON c.id = a.c_id GROUP BY a.k",
    ] {
        let p = explain(&mut s, q);
        assert!(!p.contains(" on c"), "{q}\n{p}");
        same_rows(&mut s, q);
    }
    // Kept: a column of c is used; the key is not unique; c is inner.
    for q in [
        "SELECT a.id, c.tag FROM a LEFT JOIN c ON c.id = a.c_id",
        "SELECT a.id FROM a LEFT JOIN c ON c.id = a.c_id WHERE c.id IS NULL",
        "SELECT a.id FROM a LEFT JOIN c ON c.id = a.c_id ORDER BY c.tag, a.id",
        "SELECT a.id FROM a LEFT JOIN c ON c.tag = a.k",
        "SELECT a.id FROM a JOIN c ON c.id = a.c_id",
        "SELECT count(c.id) FROM a LEFT JOIN c ON c.id = a.c_id",
        "SELECT c.tag, count(*) FROM a LEFT JOIN c ON c.id = a.c_id GROUP BY c.tag",
        // The key is fixed by c itself: ten c rows match every a row.
        "SELECT a.id FROM a LEFT JOIN c ON c.id = c.tag",
    ] {
        let p = explain(&mut s, q);
        assert!(p.contains(" on c"), "{q}\n{p}");
        same_rows(&mut s, q);
    }
    // A chain: x's only use was in c's ON; removing c leaves x unused.
    let q = "SELECT a.id FROM a LEFT JOIN a x ON x.id = a.k LEFT JOIN c ON c.id = x.c_id";
    let p = explain(&mut s, q);
    assert!(!p.contains(" on c") && !p.contains(" on a x"), "{p}");
    same_rows(&mut s, q);
}

/// Random joins built to hit every rewrite, with and without them.
#[test]
fn rewrites_never_change_results() {
    let dir = TempDir::new("rw-random");
    let mut s = session(&dir);
    tables(&mut s);
    let mut rng = Rng::new(5);
    let conds_c = [
        "c.tag = 3",
        "c.id IS NULL",
        "c.id IS NOT NULL",
        "coalesce(c.tag, 1) = 1",
        "c.tag > 4 OR a.k = 2",
        "c.id = 7",
        "NOT (c.tag = 1)",
    ];
    let conds_a = [
        "a.k = 4",
        "a.c_id = 7",
        "a.k < 2 * 5",
        "1 = 1",
        "a.k = a.k",
        "a.c_id = a.k",
    ];
    let conds_b = [
        "b.v = 3",
        "b.v IS NULL",
        "b.a_id = 9",
        "b.v = c.tag",
        "((b.v = c.tag AND a.k = 1) OR (b.v = c.tag AND b.v IS NULL))",
        "((b.v = 2 AND a.k < 5) OR (a.k < 5 AND b.v = 2 AND c.tag = 1) OR (b.v = 2 AND a.k < 5 AND c.name LIKE 'c1%'))",
        "((b.a_id = a.k AND c.tag = 2) OR (b.a_id = a.k AND c.tag = 3))",
    ];
    for _ in 0..150 {
        let left_c = rng.below(2) == 0;
        let left_b = rng.below(2) == 0;
        let mut from = format!(
            "a {} c ON c.id = a.c_id{}",
            if left_c { "LEFT JOIN" } else { "JOIN" },
            if rng.below(3) == 0 {
                " AND c.tag < 6"
            } else {
                ""
            }
        );
        let with_b = rng.below(2) == 0;
        if with_b {
            from += &format!(
                " {} b ON b.a_id = a.id",
                if left_b { "LEFT JOIN" } else { "JOIN" }
            );
        }
        let mut conds = Vec::new();
        for _ in 0..rng.below(3) {
            conds.push(conds_c[rng.below(conds_c.len() as u64) as usize]);
        }
        for _ in 0..rng.below(3) {
            conds.push(conds_a[rng.below(conds_a.len() as u64) as usize]);
        }
        if with_b {
            for _ in 0..rng.below(2) {
                conds.push(conds_b[rng.below(conds_b.len() as u64) as usize]);
            }
        }
        let outputs = match (rng.below(3), with_b) {
            (0, _) => "a.id".to_string(),
            (1, true) => "a.id, b.id, c.tag".to_string(),
            _ => "a.id, c.id".to_string(),
        };
        let filter = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
        same_rows(&mut s, &format!("SELECT {outputs} FROM {from}{filter}"));
    }
}

#[test]
fn common_parts_of_an_or_are_factored_out() {
    let dir = TempDir::new("rw-or");
    let mut s = session(&dir);
    tables(&mut s);
    // TPC-H Q19's shape: the join condition only inside the branches.
    let q19 = "SELECT a.id, c.tag FROM a, c WHERE \
               (c.id = a.c_id AND c.tag = 1 AND a.k < 5) \
               OR (a.c_id = c.id AND c.tag = 2 AND a.k BETWEEN 5 AND 9) \
               OR (c.id = a.c_id AND c.tag = 3 AND a.k > 15)";
    // The second branch writes the join condition the other way round.
    let plan = explain(&mut s, q19);
    assert!(
        plan.contains("Hash Join") || plan.contains("Merge Join") || plan.contains("Index"),
        "{plan}"
    );
    assert!(!plan.contains("(c.id = a.c_id AND"), "{plan}");
    ok(&mut s, "SET enable_rewrites = off");
    let before = explain(&mut s, q19);
    ok(&mut s, "SET enable_rewrites = on");
    assert!(!before.contains("Hash Join"), "{before}");
    let r = same_rows(&mut s, q19);
    assert!(!r.is_empty());

    // Each branch's conditions on c alone, OR-ed, filter c before the
    // join; the OR itself stays.
    let c_scan = plan
        .lines()
        .skip_while(|l| !l.contains("on c"))
        .nth(1)
        .unwrap_or_default();
    assert!(
        c_scan.contains("Filter:") && c_scan.contains(" OR "),
        "{plan}"
    );
    // Not from an OR that can fail: see the last case.

    // `x OR (x AND y)` is `x`.
    let q = "SELECT id FROM a WHERE k = 3 OR (k = 3 AND c_id = 1)";
    let plan = explain(&mut s, q);
    assert!(!plan.contains(" OR "), "{plan}");
    same_rows(&mut s, q);

    // `x = y` and `y = x` are one condition; `x < y` and `y < x` are not.
    let q = "SELECT id FROM a WHERE (k < c_id AND id < 300) OR (c_id < k AND id < 300)";
    let r = same_rows(&mut s, q);
    assert!(!r.is_empty());
    assert!(explain(&mut s, q).contains(" OR "));

    // Nothing common: unchanged.
    let q = "SELECT id FROM a WHERE (k = 3 AND c_id = 1) OR (k = 4 AND c_id = 2)";
    assert!(explain(&mut s, q).contains(" OR "));
    same_rows(&mut s, q);

    // Arithmetic could fail: `b.v / a.k` is only reached in a branch
    // where `a.k = 0` is false, and factoring would run it first.
    ok(&mut s, "INSERT INTO a VALUES (1000, 5, 0)");
    ok(&mut s, "INSERT INTO b VALUES (9000, 1000, 1)");
    let q = "SELECT b.id FROM a JOIN b ON b.a_id = a.id WHERE \
             (a.k <> 0 AND b.v / a.k > 0) OR (b.v / a.k > 0 AND a.k > 100)";
    let plan = explain(&mut s, q);
    assert!(plan.contains(" OR "), "{plan}");
    let with = s.query(q).map_err(|e| e.sqlstate());
    ok(&mut s, "SET enable_rewrites = off");
    let without = s.query(q).map_err(|e| e.sqlstate());
    ok(&mut s, "SET enable_rewrites = on");
    assert_eq!(with.map(|_| ()), without.map(|_| ()));
}
