//! Subqueries: `[NOT] EXISTS` and `[NOT] IN (SELECT ...)` as semi- and
//! anti-joins, with SQL's NULL rules (docs/loopdb/21-subqueries.md), and
//! every other subquery run by the executor: scalar, anywhere in a query,
//! correlated at any depth, in FROM, and `WITH` (docs/loopdb/24).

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

/// What used to be refused (docs/loopdb/21) now runs (docs/loopdb/24);
/// these are the errors left.
#[test]
fn subquery_errors() {
    let dir = TempDir::new("sub-errors");
    let mut s = session(&dir);
    small(&mut s);
    for (q, state) in [
        // A scalar subquery: one column, at most one row.
        ("SELECT (SELECT y FROM q) FROM p", "21000"),
        ("SELECT (SELECT y, nn FROM q WHERE id = 10)", "42601"),
        ("SELECT id FROM p WHERE x IN (SELECT y, id FROM q)", "42601"),
        ("SELECT id FROM p WHERE x IN (SELECT * FROM q)", "42601"),
        ("SELECT id FROM p WHERE x IN (SELECT 'a' FROM q)", "42804"),
        (
            "SELECT id FROM p WHERE x IN (SELECT 'a' FROM q GROUP BY y)",
            "42804",
        ),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM missing)",
            "42P01",
        ),
        // Writes do not run subqueries.
        ("UPDATE p SET x = 0 WHERE id IN (SELECT y FROM q)", "0A000"),
        ("DELETE FROM p WHERE x = (SELECT max(y) FROM q)", "0A000"),
        (
            "INSERT INTO p VALUES ((SELECT max(id) FROM q), 1, 1)",
            "0A000",
        ),
        // FROM: an alias is required, no LATERAL, at most one name per column.
        ("SELECT * FROM (SELECT 1)", "42601"),
        (
            "SELECT * FROM p, (SELECT q.y FROM q WHERE q.y = p.x) AS d",
            "42P01",
        ),
        ("SELECT * FROM (SELECT y FROM q) AS d (a, b)", "42P10"),
        ("SELECT * FROM (SELECT y FROM q) AS p, p", "42712"),
        ("SELECT d.nope FROM (SELECT y FROM q) AS d", "42703"),
        // WITH
        (
            "WITH c AS (SELECT 1), c AS (SELECT 2) SELECT * FROM c",
            "42712",
        ),
        ("WITH RECURSIVE c AS (SELECT 1) SELECT * FROM c", "0A000"),
        ("WITH c AS (SELECT * FROM c) SELECT * FROM c", "42P01"),
        ("WITH c (a, b) AS (SELECT 1) SELECT * FROM c", "42P10"),
        // An enclosing query's column in a grouped part must be grouped;
        // a name two queries could mean is ambiguous.
        (
            "SELECT x FROM p GROUP BY x HAVING EXISTS (SELECT 1 FROM q WHERE q.nn = p.nn)",
            "42803",
        ),
        (
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q, q AS r WHERE nn = 1)",
            "42702",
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

// ------------------------------------------ run by the executor (docs/loopdb/24)

/// Every subquery form the executor runs (in an OR, with LIMIT or GROUP BY,
/// as a scalar, over a FROM subquery or a WITH name) gives the rows the
/// semi- and anti-joins give, NULLs included.
#[test]
fn run_subqueries_match_joins() {
    let dir = TempDir::new("sub-run-random");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE p (id BIGINT PRIMARY KEY, x BIGINT, nn BIGINT NOT NULL)",
    );
    ok(
        &mut s,
        "CREATE TABLE q (id BIGINT PRIMARY KEY, y BIGINT, nn BIGINT NOT NULL)",
    );
    let mut rng = Rng::new(24);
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
    let all = ids(&mut s, "SELECT id FROM p");
    for _ in 0..40 {
        let lim = rng.below(22);
        let col = ["x", "nn"][rng.below(2) as usize];
        let sub = ["y", "nn"][rng.below(2) as usize];
        let cond = format!("q.{sub} = p.{col} AND q.nn < {lim}");
        let exists = ids(
            &mut s,
            &format!("SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE {cond})"),
        );
        for form in [
            format!("EXISTS (SELECT 1 FROM q WHERE {cond} LIMIT 1000)"),
            format!("id < 0 OR EXISTS (SELECT 1 FROM q WHERE {cond})"),
            format!("(SELECT count(*) FROM q WHERE {cond}) > 0"),
            format!("EXISTS (SELECT count(*) FROM q WHERE {cond} HAVING count(*) > 0)"),
            format!("EXISTS (SELECT 1 FROM (SELECT * FROM q) AS q WHERE {cond})"),
            format!("EXISTS (WITH w AS (SELECT * FROM q) SELECT 1 FROM w AS q WHERE {cond})"),
            format!("CASE WHEN EXISTS (SELECT 1 FROM q WHERE {cond}) THEN TRUE ELSE FALSE END"),
        ] {
            assert_eq!(
                ids(&mut s, &format!("SELECT id FROM p WHERE {form}")),
                exists,
                "{form}"
            );
        }
        let not_exists = ids(
            &mut s,
            &format!("SELECT id FROM p WHERE NOT EXISTS (SELECT 1 FROM q WHERE {cond})"),
        );
        assert_eq!(
            ids(&mut s, &format!("SELECT id FROM p WHERE id < 0 OR NOT EXISTS (SELECT 1 FROM q WHERE {cond} LIMIT 5)")),
            not_exists
        );
        // IN and NOT IN: the flattened result, and the rest is NULL.
        let list = format!("SELECT {sub} FROM q WHERE nn < {lim}");
        let in_ = ids(&mut s, &format!("SELECT id FROM p WHERE {col} IN ({list})"));
        let not_in = ids(
            &mut s,
            &format!("SELECT id FROM p WHERE {col} NOT IN ({list})"),
        );
        for run in [
            format!("{list} GROUP BY {sub}"),
            format!("{list} LIMIT 1000"),
        ] {
            assert_eq!(
                ids(&mut s, &format!("SELECT id FROM p WHERE {col} IN ({run})")),
                in_,
                "{run}"
            );
            assert_eq!(
                ids(
                    &mut s,
                    &format!("SELECT id FROM p WHERE {col} NOT IN ({run})")
                ),
                not_in,
                "{run}"
            );
            let null: Vec<String> = all
                .iter()
                .filter(|i| !in_.contains(i) && !not_in.contains(i))
                .cloned()
                .collect();
            assert_eq!(
                ids(
                    &mut s,
                    &format!("SELECT id FROM p WHERE ({col} NOT IN ({run})) IS NULL")
                ),
                null,
                "{run}: NULL"
            );
        }
        // A correlated count is the grouped join's.
        let counts = rows(
            &mut s,
            &format!("SELECT id, (SELECT count(*) FROM q WHERE {cond}) FROM p ORDER BY id"),
        );
        let want = rows(
            &mut s,
            &format!(
                "SELECT p.id, count(q.id) FROM p LEFT JOIN q ON {cond} GROUP BY p.id ORDER BY p.id"
            ),
        );
        assert_eq!(counts, want, "count {cond}");
    }
}

#[test]
fn scalar_subqueries() {
    let dir = TempDir::new("sub-scalar");
    let mut s = session(&dir);
    small(&mut s);
    // No row is NULL; an aggregate over no rows is its own value.
    assert_eq!(
        rows(&mut s, "SELECT (SELECT y FROM q WHERE id = 99)"),
        [["NULL"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT (SELECT count(*) FROM q WHERE id = 99)"),
        [["0"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT (SELECT y FROM q WHERE id = 13) + 1"),
        [["8"]]
    );
    // In every clause.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE x >= (SELECT max(y) FROM q WHERE y < 7)"
        ),
        ["2", "3", "5"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM p ORDER BY (SELECT count(*) FROM q WHERE q.y = p.x) DESC, id LIMIT 3"
        ),
        [["1"], ["6"], ["2"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT x, count(*) FROM p GROUP BY x HAVING count(*) > (SELECT count(*) FROM q WHERE y = 7) ORDER BY x"),
        [["1", "2"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM p JOIN q ON q.y = p.x AND q.id = (SELECT min(r.id) FROM q AS r WHERE r.y = p.x)"),
        [["3"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM p ORDER BY id LIMIT (SELECT count(*) FROM q WHERE y = 1)"
        ),
        [["1"], ["2"]]
    );
    // A grouped query may pass its group columns down.
    assert_eq!(
        rows(&mut s, "SELECT x, (SELECT count(*) FROM q WHERE q.y = p.x) FROM p WHERE x IS NOT NULL GROUP BY x ORDER BY x"),
        [["1", "2"], ["2", "1"], ["3", "0"], ["5", "0"]]
    );
    // One row is fine, a second is an error even after LIMIT 5.
    assert_eq!(
        rows(&mut s, "SELECT (SELECT y FROM q ORDER BY id LIMIT 1)"),
        [["1"]]
    );
    fails(&mut s, "SELECT (SELECT y FROM q LIMIT 5)", "21000");
    fails(
        &mut s,
        "SELECT id, (SELECT id FROM q WHERE q.y = p.x) FROM p",
        "21000",
    );
}

/// A name resolves in the nearest query that has it, at any depth; a WITH
/// query's body in the scope where the WITH is.
#[test]
fn names_resolve_in_the_nearest_query() {
    let dir = TempDir::new("sub-names");
    let mut s = session(&dir);
    small(&mut s);
    // Two levels down, to the outermost query.
    assert_eq!(
        ids(&mut s, "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE EXISTS (SELECT 1 FROM p AS r WHERE r.x = q.y AND r.id = p.id))"),
        ["1", "2", "6"]
    );
    // An inner table called p hides the outer p.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q AS p WHERE p.y = 2)"
        ),
        ["1", "2", "3", "4", "5", "6"]
    );
    // The WITH body's p is the outermost p, also where the inner query
    // that uses it has a p of its own (id 3, x 3).
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (
             WITH c AS (SELECT y FROM q WHERE q.y = p.x)
             SELECT 1 FROM p AS p WHERE p.id = 3 AND EXISTS (SELECT 1 FROM c))"
        ),
        ["1", "2", "6"]
    );
    // A FROM subquery in a correlated subquery reads the outer row.
    assert_eq!(
        rows(&mut s, "SELECT id, (SELECT count(*) FROM (SELECT y FROM q WHERE q.nn <= p.nn) AS d) FROM p ORDER BY id"),
        [["1", "2"], ["2", "3"], ["3", "3"], ["4", "3"], ["5", "3"], ["6", "3"]]
    );
}

#[test]
fn from_subqueries_and_with() {
    let dir = TempDir::new("sub-from");
    let mut s = session(&dir);
    small(&mut s);
    assert_eq!(
        rows(
            &mut s,
            "SELECT g.x, g.n FROM (SELECT x, count(*) FROM p GROUP BY x) AS g (x, n) WHERE g.n > 1"
        ),
        [["1", "2"]]
    );
    // Fewer names than columns: the rest keep theirs.
    assert_eq!(
        rows(
            &mut s,
            "SELECT a, nn FROM (SELECT id, nn FROM q WHERE id = 12) d (a)"
        ),
        [["12", "2"]]
    );
    // A WITH name used twice, a chain, one that hides a table.
    assert_eq!(
        rows(
            &mut s,
            "WITH c AS (SELECT y FROM q) SELECT count(*) FROM c, c AS d"
        ),
        [["16"]]
    );
    assert_eq!(
        rows(&mut s, "WITH a AS (SELECT y FROM q WHERE y IS NOT NULL), b (v) AS (SELECT y * 10 FROM a) SELECT sum(v) FROM b"),
        [["110"]]
    );
    assert_eq!(
        rows(&mut s, "WITH q AS (SELECT 100 AS y) SELECT y FROM q"),
        [["100"]]
    );
    assert_eq!(
        rows(&mut s, "WITH c AS (SELECT y, count(*) AS n FROM q GROUP BY y) SELECT p.id, c.n FROM p JOIN c ON c.y = p.x ORDER BY p.id"),
        [["1", "2"], ["2", "1"], ["6", "2"]]
    );
    // Every join method reads a FROM subquery like a table.
    for m in ["nestloop", "hashjoin", "mergejoin"] {
        let off: Vec<String> = ["nestloop", "hashjoin", "mergejoin"]
            .iter()
            .filter(|o| **o != m)
            .map(|o| format!("SET enable_{o} = off"))
            .collect();
        for set in &off {
            ok(&mut s, set);
        }
        assert_eq!(
            rows(&mut s, "SELECT p.id, d.n FROM p JOIN (SELECT y, count(*) AS n FROM q GROUP BY y) AS d ON d.y = p.x ORDER BY p.id"),
            [["1", "2"], ["2", "1"], ["6", "2"]],
            "{m}"
        );
        for o in ["nestloop", "hashjoin", "mergejoin"] {
            ok(&mut s, &format!("SET enable_{o} = on"));
        }
    }
    // Vectorized, as the only table.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(x) FROM (SELECT * FROM p) AS d WHERE d.x > 1"
        ),
        [["3", "10"]]
    );
    let e = explain(
        &mut s,
        "SELECT count(*) FROM (SELECT * FROM p) AS d WHERE d.x > 1",
    );
    assert!(
        e.contains("Subquery Scan on d (SubPlan 1)") && e.contains("SubPlan 1 (FROM d)"),
        "{e}"
    );
}

#[test]
fn explain_shows_subplans() {
    let dir = TempDir::new("sub-explain");
    let mut s = session(&dir);
    small(&mut s);
    let e = explain(&mut s, "SELECT id, (SELECT count(*) FROM q WHERE q.y = p.x) FROM p WHERE x IN (SELECT y FROM q GROUP BY y) OR id < 0");
    // Numbered in binding order: WHERE before the output list.
    assert!(
        e.contains("Filter: (p.x IN (SubPlan 1) OR p.id < 0)"),
        "{e}"
    );
    assert!(e.contains("SubPlan 1 (IN)"), "{e}");
    assert!(
        e.contains("SubPlan 2 (scalar, correlated: $o1 = p.x)"),
        "{e}"
    );
    assert!(e.contains("Filter: q.y = $o1"), "{e}");
}

/// The executor remembers a correlated subquery's value per outer value,
/// and forgets past `MEMO_LIMIT` values: still right with more of them.
#[test]
fn many_outer_values() {
    let dir = TempDir::new("sub-memo");
    let mut s = session(&dir);
    ok(&mut s, "CREATE TABLE a (id BIGINT PRIMARY KEY, k BIGINT)");
    ok(&mut s, "CREATE TABLE b (id BIGINT PRIMARY KEY, k BIGINT)");
    let vals: Vec<String> = (0..6000).map(|i| format!("({i}, {})", i % 5000)).collect();
    ok(&mut s, &format!("INSERT INTO a VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..9000)
        .map(|i| format!("({i}, {})", (i * 7) % 5003))
        .collect();
    ok(&mut s, &format!("INSERT INTO b VALUES {}", vals.join(",")));
    ok(&mut s, "CREATE INDEX b_k ON b (k)");
    let got = rows(
        &mut s,
        "SELECT sum((SELECT count(*) FROM b WHERE b.k = a.k)) FROM a",
    );
    let want = rows(&mut s, "SELECT count(*) FROM a JOIN b ON b.k = a.k");
    assert_eq!(got, want);
}

/// Outer names through subplans (not flattened: each level binds on its
/// own and sees the others only as outer values): the depth of each
/// name, two levels with the same column position, the nearest level
/// winning, an ambiguous nearest level, WITH bodies and WITH shadowing.
#[test]
fn outer_names_through_subplans() {
    let dir = TempDir::new("sub-outer");
    let mut s = session(&dir);
    small(&mut s);
    // q.id and p.id are both column 0 of their table; `nn` is in q (the
    // nearest) and in p; the innermost table has neither.
    let got = rows(
        &mut s,
        "SELECT p.id, (SELECT count(*) FROM q WHERE q.nn <= p.nn AND EXISTS (
           SELECT count(*) FROM (SELECT id, y AS yy FROM q) AS q2
           WHERE q2.id >= q.id AND q2.yy <= p.id AND q2.yy <> nn HAVING count(*) > 0))
         FROM p ORDER BY p.id",
    );
    let p = [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)]; // (id, nn)
    let q = [(10, 1, 1), (11, 1, 1), (12, 2, 2), (13, 7, 7)]; // (id, y, nn)
    let want: Vec<Vec<String>> = p
        .iter()
        .map(|&(pid, pnn)| {
            let n = q
                .iter()
                .filter(|&&(qid, _, qnn)| {
                    qnn <= pnn
                        && q.iter()
                            .any(|&(id2, y2, _)| id2 >= qid && y2 <= pid && y2 != qnn)
                })
                .count();
            vec![pid.to_string(), n.to_string()]
        })
        .collect();
    assert_eq!(got, want);
    assert!(want.iter().any(|r| r[1] != "0") && want.iter().any(|r| r[1] == "0"));
    // The nearest level has two `nn`: ambiguous, not the outer p.nn.
    fails(
        &mut s,
        "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q, q AS q3 WHERE q.id = q3.id AND EXISTS (
           SELECT count(*) FROM (SELECT 1 AS one) AS z WHERE nn = 1 HAVING count(*) > 0))",
        "42702",
    );
    // A WITH body's p.x is the outermost p, also where the query using
    // it has a p of its own with x at another position.
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (
             WITH c AS (SELECT y FROM q WHERE q.y = p.x)
             SELECT 1 FROM (SELECT 3 AS x, 0 AS pad) AS p WHERE EXISTS (SELECT 1 FROM c))"
        ),
        ["1", "2", "6"]
    );
    // An inner WITH hides an outer one of the same name.
    assert_eq!(
        rows(
            &mut s,
            "WITH c AS (SELECT 1 AS v) SELECT v, (WITH c AS (SELECT 2 AS v) SELECT v FROM c) FROM c"
        ),
        [["1", "2"]]
    );
}

/// Subqueries that look like semi-joins but are not: an aggregate has
/// one row whatever its input; a query without FROM has one row.
#[test]
fn aggregate_and_from_less_subqueries_are_not_joins() {
    let dir = TempDir::new("sub-notjoin");
    let mut s = session(&dir);
    small(&mut s);
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE x IN (SELECT max(y) FROM q WHERE q.y < 3)"
        ),
        ["2"]
    );
    assert_eq!(
        ids(
            &mut s,
            "SELECT id FROM p WHERE EXISTS (SELECT count(*) FROM q WHERE q.y = 99)"
        ),
        ["1", "2", "3", "4", "5", "6"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM q WHERE q.y = 7)"
        ),
        [["1"]]
    );
    assert!(rows(
        &mut s,
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM q WHERE q.y = 99)"
    )
    .is_empty());
    assert!(rows(&mut s, "SELECT 1 WHERE 5 IN (SELECT y FROM q)").is_empty());
    // Two rows match: still one row, and NOT EXISTS none.
    assert_eq!(
        rows(
            &mut s,
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM q WHERE q.y = 1)"
        ),
        [["1"]]
    );
    assert!(rows(
        &mut s,
        "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.y = 1)"
    )
    .is_empty());
    assert_eq!(
        rows(&mut s, "SELECT count(*) WHERE EXISTS (SELECT 1 FROM q)"),
        [["1"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT 7 WHERE 3 NOT IN (SELECT id FROM q)"),
        [["7"]]
    );
    // A subquery's value does not depend on the null-extended columns: a
    // WHERE over it keeps the LEFT JOIN (p 5 and 6 have no q).
    assert_eq!(
        ids(
            &mut s,
            "SELECT p.id FROM p LEFT JOIN q ON q.id = p.id + 9 WHERE coalesce(q.y, (SELECT 5)) = 5"
        ),
        ["5", "6"]
    );
    // A FROM subquery's values take its columns' types: a parameter the
    // planner types as text, given as a number.
    let r = s
        .query_with(
            "SELECT d.v FROM (SELECT $1 AS v) AS d",
            &[loopdb::sql::Value::Int(5)],
        )
        .unwrap();
    assert_eq!(r[0].rows[0][0].to_pg_text().as_deref(), Some("5"));
}

/// A scan of a FROM subquery stops where its reader stops (LIMIT): the
/// rows after it are not sent, and their errors never happen. With
/// both executors.
#[test]
fn from_subqueries_stop_at_limit() {
    let dir = TempDir::new("sub-limit");
    let mut s = session(&dir);
    ok(&mut s, "CREATE TABLE t (id BIGINT PRIMARY KEY, y BIGINT)");
    ok(&mut s, "INSERT INTO t VALUES (1, 1), (2, 0), (3, 5)");
    for vectorized in ["on", "off"] {
        ok(&mut s, &format!("SET enable_vectorized = {vectorized}"));
        assert_eq!(
            rows(&mut s, "SELECT v FROM (SELECT id AS v FROM t) AS d LIMIT 1"),
            [["1"]]
        );
        assert_eq!(
            rows(
                &mut s,
                "SELECT d.v, 10 / d.y FROM (SELECT id AS v, y FROM t) AS d LIMIT 1"
            ),
            [["1", "10"]]
        );
        assert_eq!(
            rows(&mut s, "SELECT a.v FROM (SELECT id AS v FROM t) AS a, (SELECT id AS w FROM t) AS b WHERE a.v = b.w LIMIT 2"),
            [["1"], ["2"]]
        );
    }
}

/// A semi- or anti-join by nested loop stops at each outer row's first
/// match: with an index and 20 matches per row, that is one index entry,
/// cheaper than hashing the whole inner table (loopdb 24 §7.3).
#[test]
fn nested_loop_semi_and_anti_joins_stop_at_the_first_match() {
    let dir = TempDir::new("sub-first");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, g BIGINT NOT NULL)",
    );
    ok(
        &mut s,
        "CREATE TABLE o (id BIGINT PRIMARY KEY, c BIGINT NOT NULL)",
    );
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, {})", i % 10)).collect();
    ok(&mut s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    let vals: Vec<String> = (0..40_000)
        .map(|i| format!("({i}, {})", i % 1990))
        .collect();
    ok(&mut s, &format!("INSERT INTO o VALUES {}", vals.join(",")));
    ok(&mut s, "CREATE INDEX o_c ON o (c)");
    ok(&mut s, "ANALYZE");
    for (sql, want) in [
        (
            "SELECT count(*) FROM c WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.c = c.id)",
            "10",
        ),
        (
            "SELECT count(*) FROM c WHERE EXISTS (SELECT 1 FROM o WHERE o.c = c.id)",
            "1990",
        ),
    ] {
        assert_eq!(rows(&mut s, sql), [[want]], "{sql}");
        let plan = explain(&mut s, sql);
        assert!(
            plan.contains("Nested Loop") && plan.contains("Index Scan using o_c"),
            "{sql}\n{plan}"
        );
    }
}

/// `x IN (SELECT ...)` that M5b cannot flatten (GROUP BY, a join, an
/// aggregate) and that does not read this query becomes a semi-join with
/// the subquery as a source, an inner join when the subquery's column is
/// unique (a GROUP BY key), so the join order can start from it (TPC-H
/// Q18, docs/loopdb/25). The same rows as the subplan, which `CASE WHEN
/// .. THEN TRUE ELSE FALSE END` keeps.
#[test]
fn in_over_complex_subqueries_is_a_join() {
    let dir = TempDir::new("sub-in-join");
    let mut s = session(&dir);
    small(&mut s);
    let subplan = |c: &str| format!("CASE WHEN {c} THEN TRUE ELSE FALSE END");
    for (cond, plan_has, plan_lacks) in [
        // A GROUP BY key: unique, an inner join.
        (
            "x IN (SELECT y FROM q GROUP BY y)",
            &["Subquery Scan on ANY_subquery"][..],
            &["Semi", "(IN"][..],
        ),
        (
            "x IN (SELECT y FROM q GROUP BY y HAVING count(*) > 1)",
            &["Subquery Scan on ANY_subquery"],
            &["Semi", "(IN"],
        ),
        // Not unique: q.y twice over a join, the key not the column.
        (
            "x IN (SELECT q.y FROM q JOIN q AS q2 ON q2.nn = q.nn)",
            &["Semi Join", "Subquery Scan on ANY_subquery"],
            &["(IN"],
        ),
        (
            "nn IN (SELECT max(nn) FROM q GROUP BY y)",
            &["Semi Join", "Subquery Scan on ANY_subquery"],
            &["(IN"],
        ),
        // One row: unique whatever the key.
        (
            "x IN (SELECT min(y) FROM q)",
            &["Subquery Scan on ANY_subquery"],
            &["Semi", "(IN"],
        ),
        // Reads this query: stays a subplan.
        (
            "x IN (SELECT y FROM q GROUP BY y HAVING count(*) >= p.nn - 3)",
            &["SubPlan 1 (IN, correlated"],
            &["ANY_subquery"],
        ),
    ] {
        let sql = format!("SELECT id FROM p WHERE {cond}");
        let want = ids(&mut s, &format!("SELECT id FROM p WHERE {}", subplan(cond)));
        assert_eq!(ids(&mut s, &sql), want, "{sql}");
        let plan = explain(&mut s, &sql);
        for p in plan_has {
            assert!(plan.contains(p), "{sql}: no {p}\n{plan}");
        }
        for p in plan_lacks {
            assert!(!plan.contains(p), "{sql}: {p}\n{plan}");
        }
        for set in ["enable_hashjoin", "enable_rewrites"] {
            ok(&mut s, &format!("SET {set} = off"));
            assert_eq!(ids(&mut s, &sql), want, "{sql}, {set} off");
            ok(&mut s, &format!("SET {set} = on"));
        }
    }
    // Reading an enclosing query (not this one) is still a join: the
    // outer value goes in as the subquery's argument.
    let cond = "EXISTS (SELECT 1 FROM q WHERE q.nn <= p.nn AND q.y IN (SELECT y FROM q AS q3 GROUP BY y HAVING count(*) + 1 >= p.nn) LIMIT 5)";
    let sql = format!("SELECT id FROM p WHERE {cond}");
    let want = ids(&mut s, &format!("SELECT id FROM p WHERE {}", subplan(cond)));
    assert_eq!(ids(&mut s, &sql), want);
    assert!(!want.is_empty() && want.len() < 6, "{want:?}");
    assert!(explain(&mut s, &sql).contains("ANY_subquery"));
    // Parameters and errors as in a subplan.
    let r = s
        .query_with(
            "SELECT id FROM p WHERE x IN (SELECT y FROM q GROUP BY y HAVING count(*) >= $1)",
            &[loopdb::sql::Value::Int(2)],
        )
        .unwrap();
    let got: Vec<String> = r[0]
        .rows
        .iter()
        .map(|r| r[0].to_pg_text().unwrap())
        .collect();
    assert_eq!(got, ["1", "6"]);
    // A parameter tested against the subquery takes its column's type,
    // as a join (this one), a semi join (M5b) and a subplan. An untyped
    // parameter reads as text: typed after the check, it was a 42804.
    for (sql, plan) in [
        (
            "SELECT id FROM p WHERE $1 IN (SELECT y FROM q GROUP BY y)",
            "ANY_subquery",
        ),
        (
            "SELECT id FROM p WHERE $1 IN (SELECT y FROM q)",
            "Semi Join",
        ),
        (
            "SELECT id FROM p WHERE $1 IN (SELECT y FROM q GROUP BY y) OR id < 0",
            "(IN",
        ),
    ] {
        assert!(
            explain(&mut s, &sql.replace("$1", "1")).contains(plan),
            "{sql}"
        );
        let d = s.describe(&Session::parse_one(sql).unwrap()).unwrap();
        assert_eq!(d.params, vec![Some(loopdb::sql::DataType::Int)], "{sql}");
        let r = s.query_with(sql, &[loopdb::sql::Value::Int(1)]).unwrap();
        assert_eq!(r[0].rows.len(), 6, "{sql}");
    }
    fails(
        &mut s,
        "SELECT id FROM p WHERE id IN (SELECT 'a' FROM q GROUP BY y)",
        "42804",
    );
    fails(
        &mut s,
        "SELECT id FROM p WHERE id IN (SELECT y, nn FROM q GROUP BY y, nn)",
        "42601",
    );
    // A LEFT JOIN of a grouped subquery on its key, unused: removed.
    let sql = "SELECT p.id FROM p LEFT JOIN (SELECT y FROM q GROUP BY y) AS d ON d.y = p.x";
    assert!(!explain(&mut s, sql).contains("Subquery Scan"), "{sql}");
    assert_eq!(ids(&mut s, sql), ["1", "2", "3", "4", "5", "6"]);
    // On part of the key (y of y, id): y = 1 has two groups, the join
    // repeats p 1 and 6 and stays.
    let sql = "SELECT p.id FROM p LEFT JOIN (SELECT y, id FROM q GROUP BY y, id) AS d ON d.y = p.x ORDER BY p.id";
    assert!(explain(&mut s, sql).contains("Subquery Scan"), "{sql}");
    assert_eq!(ids(&mut s, sql), ["1", "1", "2", "3", "4", "5", "6", "6"]);
}

/// HAVING keeps a share of the groups (PostgreSQL's default selectivity:
/// a third for an inequality), not all of them.
#[test]
fn having_is_estimated() {
    let dir = TempDir::new("sub-having");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT NOT NULL)",
    );
    let vals: Vec<String> = (0..3000).map(|i| format!("({i}, {})", i % 300)).collect();
    ok(&mut s, &format!("INSERT INTO t VALUES {}", vals.join(",")));
    ok(&mut s, "ANALYZE");
    let plan = explain(&mut s, "SELECT g FROM t GROUP BY g");
    assert!(plan.contains("rows=300)"), "{plan}");
    let plan = explain(&mut s, "SELECT g FROM t GROUP BY g HAVING count(*) > 5");
    assert!(plan.contains("rows=100)"), "{plan}");
}
