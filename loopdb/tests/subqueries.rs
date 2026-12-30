//! Subqueries (docs/loopdb/21-subqueries.md): `[NOT] EXISTS` and
//! `[NOT] IN (SELECT ...)` as semi- and anti-joins, with SQL's NULL rules.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::Session;
use loopdb::{Database, Options};

fn session(dir: &TempDir) -> Session {
    Session::new(Database::open(dir.path().join("s.db"), Options::default()).unwrap())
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

/// The single column of `sql`'s rows, sorted.
#[track_caller]
fn ids(s: &mut Session, sql: &str) -> Vec<String> {
    let mut v: Vec<String> = rows(s, sql).into_iter().map(|r| r[0].clone()).collect();
    v.sort_by_key(|x| x.parse::<i64>().unwrap_or(i64::MAX));
    v
}

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

#[track_caller]
fn fails(s: &mut Session, sql: &str, state: &str) {
    match s.query(sql) {
        Ok(_) => panic!("{sql}: should fail with {state}"),
        Err(e) => assert_eq!(e.sqlstate(), state, "{sql}: {e}"),
    }
}

/// `p` (1..6, `x` nullable) and `q` (`y` nullable, duplicates).
fn small(s: &mut Session) {
    ok(
        s,
        "CREATE TABLE p (id BIGINT PRIMARY KEY, x BIGINT, nn BIGINT NOT NULL)",
    );
    ok(
        s,
        "CREATE TABLE q (id BIGINT PRIMARY KEY, y BIGINT, nn BIGINT NOT NULL)",
    );
    ok(
        s,
        "INSERT INTO p VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3), (4, NULL, 4), (5, 5, 5), (6, 1, 6)",
    );
    ok(
        s,
        "INSERT INTO q VALUES (10, 1, 1), (11, 1, 1), (12, 2, 2), (13, 7, 7)",
    );
}

#[test]
fn exists_and_in_return_each_outer_row_once() {
    let dir = TempDir::new("sub-semi");
    let mut s = session(&dir);
    small(&mut s);
    // q has two rows with y = 1: a join would return p 1 and p 6 twice.
    assert_eq!(
        ids(&mut s, "SELECT id FROM p WHERE x IN (SELECT y FROM q)"),
        ["1", "2", "6"]
    );
    assert_eq!(
        ids(
            &mut s,
            "SELECT p.id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.y = p.x)"
        ),
        ["1", "2", "6"]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM p JOIN q ON q.y = p.x").len(),
        1
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM p JOIN q ON q.y = p.x"),
        [["5"]]
    );
    // Uncorrelated EXISTS: all rows or none.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE y = 7)"
        )
        .len(),
        6
    );
    assert!(ids(
        &mut s,
        "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE y = 8)"
    )
    .is_empty());
    // NOT EXISTS: rows with no match, including x NULL.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.y = p.x)"
        ),
        ["3", "4", "5"]
    );
    // NOT NOT EXISTS is EXISTS; NOT (x IN ...) is x NOT IN.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE NOT NOT EXISTS (SELECT 1 FROM q WHERE q.y = p.x)"
        ),
        ["1", "2", "6"]
    );
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE NOT (nn IN (SELECT nn FROM q))"
        ),
        ["3", "4", "5", "6"]
    );
    // An expression on both sides, and other conditions around.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE x + 1 IN (SELECT y + 1 FROM q WHERE q.id > 10) AND id < 6"
        ),
        ["1", "2"]
    );
}

/// `x NOT IN (SELECT y ...)` is not `NOT EXISTS (... y = x)`: NULL on
/// either side makes it NULL, so not TRUE.
#[test]
fn not_in_follows_sql_null_rules() {
    let dir = TempDir::new("sub-notin");
    let mut s = session(&dir);
    small(&mut s);
    // No NULL among q.y: rows whose x is not 1, 2, 7; x NULL is unknown.
    assert_eq!(
        ids(&mut s, "SELECT id FROM p WHERE x NOT IN (SELECT y FROM q)"),
        ["3", "5"]
    );
    // A NULL in the subquery: nothing is certainly not in it.
    ok(&mut s, "INSERT INTO q VALUES (14, NULL, 9)");
    assert!(ids(&mut s, "SELECT id FROM p WHERE x NOT IN (SELECT y FROM q)").is_empty());
    // ... unless the NULL row is filtered out.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE x NOT IN (SELECT y FROM q WHERE nn < 9)"
        ),
        ["3", "5"]
    );
    // An empty subquery: everything is not in it, NULL too.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE x NOT IN (SELECT y FROM q WHERE nn > 100)"
        )
        .len(),
        6
    );
    // NOT EXISTS ignores the NULLs.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.y = p.x)"
        ),
        ["3", "4", "5"]
    );
    // Both sides NOT NULL: a plain anti-join on `=`, which may be hashed.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE nn NOT IN (SELECT nn FROM q)"
        ),
        ["3", "4", "5", "6"]
    );
    let plain = explain(
        &mut s,
        "SELECT id FROM p WHERE nn NOT IN (SELECT nn FROM q)",
    );
    assert!(!plain.contains("IS NULL"), "{plain}");
    let aware = explain(&mut s, "SELECT id FROM p WHERE x NOT IN (SELECT y FROM q)");
    assert!(
        aware.contains("Anti Join") && aware.contains("IS NULL"),
        "{aware}"
    );
}

#[test]
fn names_resolve_in_the_subquery_first() {
    let dir = TempDir::new("sub-scope");
    let mut s = session(&dir);
    small(&mut s);
    // `id` and `nn` are q's inside the subquery; `p.x` is the outer row.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE id = 12 AND nn = p.x)"
        ),
        ["2"]
    );
    // The same alias inside shadows the outer table.
    assert_eq!(
        ids(
            &mut s,
            "SELECT p.id FROM p WHERE EXISTS (SELECT 1 FROM q p WHERE p.y = 7)"
        )
        .len(),
        6
    );
    // The IN test expression is the outer query's.
    assert_eq!(
        ids(&mut s, "SELECT id FROM p WHERE id IN (SELECT y FROM q)"),
        ["1", "2"]
    );
    // The outer query does not see the subquery's table.
    fails(
        &mut s,
        "SELECT q.id FROM p WHERE EXISTS (SELECT 1 FROM q)",
        "42P01",
    );
    fails(
        &mut s,
        "SELECT y FROM p WHERE EXISTS (SELECT 1 FROM q)",
        "42703",
    );
    // SELECT * is the outer tables only.
    assert_eq!(
        rows(
            &mut s,
            "SELECT * FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.y = p.x) AND id = 1"
        ),
        [["1", "1", "1"]]
    );
    // Two subqueries do not see each other.
    fails(
        &mut s,
        "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q a) AND EXISTS (SELECT 1 FROM q b WHERE b.y = a.y)",
        "42P01",
    );
}

#[test]
fn unsupported_subqueries_are_errors() {
    let dir = TempDir::new("sub-unsupported");
    let mut s = session(&dir);
    small(&mut s);
    for (q, state) in [
        ("SELECT (SELECT 1 FROM q) FROM p", "0A000"),
        (
            "SELECT id FROM p WHERE id = 1 OR EXISTS (SELECT 1 FROM q)",
            "0A000",
        ),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT count(*) FROM q)",
            "0A000",
        ),
        (
            "SELECT id FROM p WHERE x IN (SELECT y FROM q GROUP BY y)",
            "0A000",
        ),
        (
            "SELECT id FROM p WHERE x IN (SELECT y FROM q LIMIT 1)",
            "0A000",
        ),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q JOIN p r ON r.id = q.id)",
            "0A000",
        ),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE EXISTS (SELECT 1 FROM p))",
            "0A000",
        ),
        ("SELECT 1 WHERE EXISTS (SELECT 1 FROM q)", "0A000"),
        ("SELECT id FROM p WHERE x IN (SELECT y, id FROM q)", "42601"),
        ("SELECT id FROM p WHERE x IN (SELECT * FROM q)", "42601"),
        ("UPDATE p SET x = 0 WHERE id IN (SELECT y FROM q)", "0A000"),
        ("SELECT id FROM p WHERE x IN (SELECT 'a' FROM q)", "42804"),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM missing)",
            "42P01",
        ),
    ] {
        fails(&mut s, q, state);
    }
}

#[test]
fn plans_are_semi_and_anti_joins() {
    let dir = TempDir::new("sub-plans");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, region BIGINT NOT NULL)",
    );
    ok(
        &mut s,
        "CREATE TABLE o (id BIGINT PRIMARY KEY, c_id BIGINT NOT NULL, amount BIGINT NOT NULL)",
    );
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, {})", i % 50)).collect();
    ok(&mut s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    for chunk in 0..4 {
        let vals: Vec<String> = (chunk * 5000..(chunk + 1) * 5000)
            .map(|i| format!("({i}, {}, {})", (i * 7919) % 1500, i % 1000))
            .collect();
        ok(&mut s, &format!("INSERT INTO o VALUES {}", vals.join(",")));
    }
    ok(&mut s, "CREATE INDEX o_c ON o (c_id)");
    ok(&mut s, "ANALYZE");
    // Few outer rows: probe the index once each, stop at the first match.
    let p = explain(
        &mut s,
        "SELECT id FROM c WHERE id < 20 AND EXISTS (SELECT 1 FROM o WHERE o.c_id = c.id)",
    );
    assert!(
        p.starts_with("Nested Loop Semi Join") && p.contains("Index Scan using o_c"),
        "{p}"
    );
    // All customers: hash the orders once.
    let p = explain(
        &mut s,
        "SELECT id FROM c WHERE id IN (SELECT c_id FROM o WHERE amount > 990)",
    );
    assert!(p.contains("Semi Join"), "{p}");
    let p = explain(
        &mut s,
        "SELECT id FROM c WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.c_id = c.id)",
    );
    assert!(p.contains("Anti Join"), "{p}");
    // Every customer with id >= 1500 has no order.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM c WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.c_id = c.id)"
        ),
        [["500"]]
    );
    // Same answer by each join method.
    let q = "SELECT count(*) FROM c WHERE id IN (SELECT c_id FROM o WHERE amount > 990) AND region < 10";
    let want = rows(&mut s, q);
    for m in ["nestloop", "hashjoin", "mergejoin"] {
        for other in ["nestloop", "hashjoin", "mergejoin"] {
            ok(
                &mut s,
                &format!(
                    "SET enable_{other} = {}",
                    if other == m { "on" } else { "off" }
                ),
            );
        }
        assert_eq!(rows(&mut s, q), want, "{m}");
    }
}

/// `a LEFT JOIN b ... WHERE EXISTS (... = b.x)`: a NULL `b` never has a
/// match, so the LEFT JOIN is inner (docs/loopdb/20 §3) and may move.
#[test]
fn a_semi_join_makes_a_left_join_inner() {
    let dir = TempDir::new("sub-left");
    let mut s = session(&dir);
    small(&mut s);
    let q = "SELECT p.id, r.id FROM p LEFT JOIN p r ON r.id = p.x + 1 \
             WHERE EXISTS (SELECT 1 FROM q WHERE q.y = r.x)";
    let p = explain(&mut s, q);
    assert!(!p.contains("Left"), "{p}");
    let with = rows(&mut s, q);
    ok(&mut s, "SET enable_rewrites = off");
    assert!(explain(&mut s, q).contains("Left"));
    assert_eq!(rows(&mut s, q), with);
    // NOT EXISTS keeps it LEFT: a NULL row has no match, so passes.
    ok(&mut s, "SET enable_rewrites = on");
    let q = "SELECT p.id, r.id FROM p LEFT JOIN p r ON r.id = p.x + 1 \
             WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.y = r.x)";
    assert!(explain(&mut s, q).contains("Left"));
    assert!(rows(&mut s, q).iter().any(|r| r[1] == "NULL"));
}

/// Random subqueries against the same queries written as joins and
/// counts, the definitions of IN and EXISTS.
#[test]
fn subqueries_match_their_definitions() {
    let dir = TempDir::new("sub-random");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE p (id BIGINT PRIMARY KEY, x BIGINT, nn BIGINT NOT NULL)",
    );
    ok(
        &mut s,
        "CREATE TABLE q (id BIGINT PRIMARY KEY, y BIGINT, nn BIGINT NOT NULL)",
    );
    let mut rng = Rng::new(21);
    for (t, n) in [("p", 60), ("q", 80)] {
        let vals: Vec<String> = (0..n)
            .map(|i| {
                let x = if rng.below(6) == 0 {
                    "NULL".into()
                } else {
                    rng.below(20).to_string()
                };
                format!("({i}, {x}, {})", rng.below(20))
            })
            .collect();
        ok(
            &mut s,
            &format!("INSERT INTO {t} VALUES {}", vals.join(",")),
        );
    }
    ok(&mut s, "CREATE INDEX q_y ON q (y)");
    for _ in 0..60 {
        let lim = rng.below(20);
        let col = ["x", "nn"][rng.below(2) as usize];
        let sub = ["y", "nn"][rng.below(2) as usize];
        // EXISTS: count of matches > 0.
        let got = ids(&mut s, &format!("SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.{sub} = p.{col} AND q.nn < {lim})"));
        let want = ids(
            &mut s,
            &format!(
                "SELECT p.id FROM p JOIN q ON q.{sub} = p.{col} AND q.nn < {lim} GROUP BY p.id"
            ),
        );
        assert_eq!(got, want, "exists {col} {sub} {lim}");
        let all = ids(&mut s, "SELECT id FROM p");
        let not_exists = ids(&mut s, &format!("SELECT id FROM p WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.{sub} = p.{col} AND q.nn < {lim})"));
        let mut both = [got.clone(), not_exists].concat();
        both.sort_by_key(|x| x.parse::<i64>().unwrap());
        assert_eq!(both, all, "exists + not exists = all");
        // IN is EXISTS with `=`.
        let in_ = ids(
            &mut s,
            &format!("SELECT id FROM p WHERE {col} IN (SELECT {sub} FROM q WHERE nn < {lim})"),
        );
        assert_eq!(in_, got, "in {col} {sub} {lim}");
        // NOT IN: TRUE only if no match and neither side NULL (unless empty).
        let empty = rows(&mut s, &format!("SELECT count(*) FROM q WHERE nn < {lim}")) == [["0"]];
        let sub_null = rows(
            &mut s,
            &format!("SELECT count(*) FROM q WHERE nn < {lim} AND {sub} IS NULL"),
        ) != [["0"]];
        let not_in = ids(
            &mut s,
            &format!("SELECT id FROM p WHERE {col} NOT IN (SELECT {sub} FROM q WHERE nn < {lim})"),
        );
        let want_not_in = if empty {
            all.clone()
        } else if sub_null {
            Vec::new()
        } else {
            ids(&mut s, &format!("SELECT id FROM p WHERE {col} IS NOT NULL AND NOT EXISTS (SELECT 1 FROM q WHERE q.{sub} = p.{col} AND q.nn < {lim})"))
        };
        assert_eq!(not_in, want_not_in, "not in {col} {sub} {lim}");
    }
}

/// IN on a unique key matches at most once: an inner join, which the
/// join order search may start from the subquery's table (rewrite 6).
#[test]
fn a_semi_join_on_a_unique_key_is_an_inner_join() {
    let dir = TempDir::new("sub-unique");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, region BIGINT NOT NULL, code BIGINT)",
    );
    ok(
        &mut s,
        "CREATE TABLE o (id BIGINT PRIMARY KEY, c_id BIGINT NOT NULL)",
    );
    ok(&mut s, "CREATE UNIQUE INDEX c_code ON c (code)");
    let vals: Vec<String> = (0..2000)
        .map(|i| format!("({i}, {}, {})", i % 50, i * 3))
        .collect();
    ok(&mut s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..20000)
        .map(|i| format!("({i}, {})", (i * 7919) % 2000))
        .collect();
    ok(&mut s, &format!("INSERT INTO o VALUES {}", vals.join(",")));
    ok(&mut s, "CREATE INDEX o_c ON o (c_id)");
    ok(&mut s, "ANALYZE");
    for (q, probe) in [
        (
            "SELECT o.id FROM o WHERE o.c_id IN (SELECT c.id FROM c WHERE c.region = 3)",
            // The 40 customers first, then the orders index.
            true,
        ),
        (
            // A unique index, not the primary key; the key is an
            // expression of `o`, so no index on `o` helps.
            "SELECT o.id FROM o WHERE EXISTS (SELECT 1 FROM c WHERE c.code = o.c_id * 3 AND c.region = 3)",
            false,
        ),
    ] {
        let p = explain(&mut s, q);
        assert!(!p.contains("Semi"), "{p}");
        assert_eq!(p.contains("Index Scan using o_c"), probe, "{p}");
        let got = ids(&mut s, q);
        ok(&mut s, "SET enable_rewrites = off");
        assert!(explain(&mut s, q).contains("Semi Join"));
        assert_eq!(ids(&mut s, q), got);
        ok(&mut s, "SET enable_rewrites = on");
    }
    assert_eq!(
        ids(
            &mut s,
            "SELECT o.id FROM o WHERE o.c_id IN (SELECT c.id FROM c WHERE c.region = 3)"
        )
        .len(),
        400
    );
    // Not unique: o.c_id repeats, so the semi-join stays.
    let q = "SELECT c.id FROM c WHERE c.id IN (SELECT o.c_id FROM o WHERE o.id < 100)";
    assert!(explain(&mut s, q).contains("Semi Join"));
    assert_eq!(ids(&mut s, q).len(), 100);
    // An anti-join stays, unique or not.
    let q = "SELECT o.id FROM o WHERE o.c_id NOT IN (SELECT c.id FROM c WHERE c.region = 3)";
    assert!(explain(&mut s, q).contains("Anti Join"));
    assert_eq!(ids(&mut s, q).len(), 19600);
}

/// The estimated rows of a plan's top line.
fn top_rows(s: &mut Session, sql: &str) -> f64 {
    let p = explain(s, sql);
    let first = p.lines().next().unwrap();
    let r = first.rsplit("rows=").next().unwrap();
    r.trim_end_matches(')').parse().unwrap()
}

/// EXISTS and NOT EXISTS split the outer rows: their estimates add up,
/// with or without a join before them (docs/loopdb/21 §6).
#[test]
fn semi_and_anti_estimates_split_the_outer_rows() {
    let dir = TempDir::new("sub-estimate");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, region BIGINT NOT NULL)",
    );
    ok(
        &mut s,
        "CREATE TABLE o (id BIGINT PRIMARY KEY, c_id BIGINT NOT NULL, day BIGINT NOT NULL)",
    );
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, {})", i % 50)).collect();
    ok(&mut s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..20000)
        .map(|i| format!("({i}, {}, {})", (i * 7919) % 2000, i % 365))
        .collect();
    ok(&mut s, &format!("INSERT INTO o VALUES {}", vals.join(",")));
    ok(&mut s, "ANALYZE");
    for (from, outer) in [
        ("c", "SELECT c.id FROM c WHERE c.region < 25"),
        // A join first: the subquery level is in the join order's tail.
        (
            "c JOIN c d ON d.id = c.id",
            "SELECT c.id FROM c JOIN c d ON d.id = c.id WHERE c.region < 25",
        ),
    ] {
        let all = top_rows(&mut s, outer);
        let cond = "SELECT 1 FROM o WHERE o.c_id = c.id AND o.day < 30";
        let semi = top_rows(
            &mut s,
            &format!("SELECT c.id FROM {from} WHERE c.region < 25 AND EXISTS ({cond})"),
        );
        let anti = top_rows(
            &mut s,
            &format!("SELECT c.id FROM {from} WHERE c.region < 25 AND NOT EXISTS ({cond})"),
        );
        assert!(
            semi > 0.0 && anti > 0.0 && semi != anti,
            "{from}: {semi} {anti}"
        );
        assert!(
            (semi + anti - all).abs() <= 2.0,
            "{from}: {semi} + {anti} vs {all}"
        );
    }
}
