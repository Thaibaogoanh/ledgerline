//! Vectorized execution (docs/loopdb/22-vectorized.md): every query
//! here runs with `SET enable_vectorized` on and off, and must give the
//! same rows, or the same error.

mod common;

use common::{Rng, TempDir};
use loopdb::sql::{Session, Value};
use loopdb::{Database, Options};

fn session(dir: &TempDir) -> Session {
    Session::new(Database::open(dir.path().join("v.db"), Options::default()).unwrap())
}

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

/// Rows as text, or the SQLSTATE.
fn run(s: &mut Session, sql: &str, params: &[Value]) -> Result<Vec<Vec<String>>, String> {
    match s.query_with(sql, params) {
        Ok(r) => Ok(r
            .last()
            .unwrap()
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                    .collect()
            })
            .collect()),
        Err(e) => Err(e.sqlstate().to_string()),
    }
}

fn explain(s: &mut Session, sql: &str) -> String {
    run(s, &format!("EXPLAIN {sql}"), &[])
        .unwrap()
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `sql` both ways; the result (rows in order, or error) must match.
#[track_caller]
fn same(s: &mut Session, sql: &str, params: &[Value]) -> Result<Vec<Vec<String>>, String> {
    ok(s, "SET enable_vectorized = off");
    let want = run(s, sql, params);
    ok(s, "SET enable_vectorized = on");
    let got = run(s, sql, params);
    assert_eq!(got, want, "{sql}");
    got
}

/// `t`: `n` rows, ids 0..n; `x` NULL every 7th row and 0 every 50th, `s`
/// text with NULLs, `b` boolean, `big` near the top of BIGINT.
fn table(s: &mut Session, n: i64) {
    ok(
        s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, x BIGINT, \
         s TEXT, b BOOLEAN, big BIGINT NOT NULL, pad TEXT)",
    );
    ok(s, "CREATE INDEX t_g ON t (g)");
    let mut i = 0;
    while i < n {
        let vals: Vec<String> = (i..(i + 500).min(n))
            .map(|i| {
                let x = if i % 7 == 3 {
                    "NULL".into()
                } else if i % 50 == 0 {
                    "0".into()
                } else {
                    ((i * 37) % 101 - 30).to_string()
                };
                let st = match i % 5 {
                    0 => "NULL".into(),
                    k => format!("'w{}{}'", k, i % 3),
                };
                let b = ["TRUE", "FALSE", "NULL"][(i % 3) as usize];
                format!(
                    "({i}, {}, {x}, {st}, {b}, {}, 'padding text that is not read {i}')",
                    i % 9,
                    i64::MAX - 1000 + (i % 3)
                )
            })
            .collect();
        ok(s, &format!("INSERT INTO t VALUES {}", vals.join(",")));
        i += 500;
    }
    ok(s, "ANALYZE");
}

#[test]
fn single_table_queries_run_vectorized() {
    let dir = TempDir::new("vec-explain");
    let mut s = session(&dir);
    table(&mut s, 100);
    for q in [
        "SELECT id FROM t WHERE x > 3",
        "SELECT g, count(*) FROM t GROUP BY g",
        "SELECT id FROM t WHERE g = 2 ORDER BY x LIMIT 3",
    ] {
        assert!(
            explain(&mut s, q).ends_with("Execution: vectorized (batches of up to 1024 rows)"),
            "{q}"
        );
    }
    // Joins and queries without FROM: the row executor.
    for q in ["SELECT t.id FROM t JOIN t u ON u.id = t.x", "SELECT 1 + 1"] {
        assert!(!explain(&mut s, q).contains("vectorized"), "{q}");
    }
    ok(&mut s, "SET enable_vectorized = off");
    assert!(!explain(&mut s, "SELECT id FROM t").contains("vectorized"));
    assert_eq!(
        run(&mut s, "SHOW enable_vectorized", &[]).unwrap(),
        [["off"]]
    );
}

/// Batches are 16, 32, ... 1,024 rows: every boundary.
#[test]
fn batch_boundaries() {
    for n in [
        0, 1, 15, 16, 17, 47, 48, 49, 1007, 1008, 1009, 2031, 2032, 2033, 3000,
    ] {
        let dir = TempDir::new("vec-sizes");
        let mut s = session(&dir);
        table(&mut s, n);
        for q in [
            "SELECT count(*), sum(x), min(s), max(id) FROM t",
            "SELECT id, x * 2 FROM t WHERE x > 10",
            "SELECT g, count(x), sum(id) FROM t GROUP BY g ORDER BY g",
            "SELECT id FROM t WHERE id % 100 = 99 LIMIT 5 OFFSET 2",
        ] {
            let _ = same(&mut s, q, &[]);
        }
        let r = same(&mut s, "SELECT count(*) FROM t", &[]).unwrap();
        assert_eq!(r, [[n.to_string()]]);
    }
}

/// Errors are the row executor's: the first failing row in scan order,
/// and none it would not reach.
#[test]
fn errors_are_the_row_executors() {
    let dir = TempDir::new("vec-errors");
    let mut s = session(&dir);
    table(&mut s, 3000);
    // `x` is 0 every 50th row: the AND stops before the division.
    let r = same(
        &mut s,
        "SELECT count(*) FROM t WHERE x <> 0 AND 1000 / x > 10",
        &[],
    );
    assert!(r.is_ok());
    // ... in a later conjunct too, and in a separate WHERE condition.
    assert!(same(&mut s, "SELECT id, 1000 / x FROM t WHERE x <> 0", &[]).is_ok());
    // Division by zero is raised.
    assert_eq!(
        same(&mut s, "SELECT 1000 / x FROM t", &[]),
        Err("22012".into())
    );
    assert_eq!(
        same(&mut s, "SELECT sum(1000 / x) FROM t", &[]),
        Err("22012".into())
    );
    // Row 0 has x = 0, and LIMIT 1 reads it.
    assert_eq!(
        same(&mut s, "SELECT 1000 / x FROM t LIMIT 1", &[]),
        Err("22012".into())
    );
    // OFFSET skips row 0 without projecting it; LIMIT stops before row 9
    // (the next x = 0: 9 * 37 % 101 = 30).
    assert!(same(&mut s, "SELECT 1000 / x FROM t OFFSET 1 LIMIT 8", &[]).is_ok());
    assert_eq!(
        same(&mut s, "SELECT 1000 / x FROM t OFFSET 1 LIMIT 60", &[]),
        Err("22012".into())
    );
    // Overflow in row 1 (big + id * 1000), division by zero in row 50:
    // the first one in scan order, in either column order.
    assert_eq!(
        same(
            &mut s,
            "SELECT big + id * 1000, 1000 / x FROM t WHERE id > 0",
            &[]
        ),
        Err("22003".into())
    );
    assert_eq!(
        same(
            &mut s,
            "SELECT 1000 / (x - x), big + 2000 FROM t WHERE id > 0",
            &[]
        ),
        Err("22012".into())
    );
    // Overflow in a running sum, which no single row overflows.
    assert_eq!(
        same(&mut s, "SELECT sum(big) FROM t", &[]),
        Err("22003".into())
    );
    assert!(same(&mut s, "SELECT sum(big - big + 1) FROM t", &[]).is_ok());
    // A condition that is not a boolean (an integer is: x <> 0).
    assert_eq!(
        same(&mut s, "SELECT id FROM t WHERE s", &[]).map(|_| ()),
        Err("42804".into())
    );
    // Negating the smallest BIGINT.
    ok(
        &mut s,
        "INSERT INTO t VALUES (100000, 1, -9223372036854775807 - 1, NULL, NULL, 0, '')",
    );
    assert_eq!(
        same(&mut s, "SELECT -x FROM t WHERE id >= 99999", &[]),
        Err("22003".into())
    );
}

/// Parameters, index ranges, three-valued logic, text, functions.
#[test]
fn every_kind_of_expression() {
    let dir = TempDir::new("vec-exprs");
    let mut s = session(&dir);
    table(&mut s, 2500);
    for q in [
        "SELECT id FROM t WHERE x IS NULL",
        "SELECT id, x IS NOT NULL, b, NOT b FROM t WHERE id < 50",
        "SELECT id FROM t WHERE (x > 10 OR b) AND NOT (s IS NULL)",
        "SELECT id FROM t WHERE x > 10 OR x IS NULL",
        "SELECT id, b AND x > 0, b OR x > 0 FROM t WHERE id < 30",
        "SELECT id FROM t WHERE s LIKE 'w1%' AND id % 2 = 0",
        "SELECT id FROM t WHERE s NOT LIKE '%2'",
        "SELECT id, s || '-' || g, lower(s), upper(s), length(s) FROM t WHERE id < 40",
        "SELECT id, coalesce(x, -1), abs(x), -x FROM t WHERE id < 40",
        "SELECT id FROM t WHERE x IN (1, 2, 3, NULL) OR x NOT IN (5, 6)",
        "SELECT id FROM t WHERE x BETWEEN 5 AND 20",
        "SELECT id FROM t WHERE g = 3 AND id > 100",
        "SELECT id FROM t WHERE s = 'w10' OR s > 'w3'",
        "SELECT id FROM t WHERE s = '5'",
        "SELECT CAST(x AS TEXT) || 'z' FROM t WHERE id < 20",
        "SELECT x % 7, x / 3, x - g * 2 FROM t WHERE x <> 0",
        "SELECT id FROM t WHERE b = TRUE",
        "SELECT id FROM t WHERE x > 1 AND x > 2 AND x > 3 AND x < 50",
        "SELECT id FROM t WHERE 1 = 1 AND x > 5",
        "SELECT id FROM t ORDER BY x DESC, id LIMIT 20",
        "SELECT id, x FROM t ORDER BY s, id",
        "SELECT g, s, count(*), count(x), sum(x), min(x), max(s) FROM t GROUP BY g, s ORDER BY g, s",
        "SELECT s, count(*) FROM t GROUP BY s ORDER BY s",
        "SELECT b, sum(x) FROM t GROUP BY b ORDER BY b",
        "SELECT x % 3, count(*) FROM t GROUP BY x % 3 HAVING count(*) > 10 ORDER BY 1",
        "SELECT count(*) FROM t WHERE id > 1000000",
        "SELECT g, count(*) FROM t WHERE id > 1000000 GROUP BY g",
        "SELECT sum(x), min(x), max(x), count(s) FROM t WHERE g = 4",
    ] {
        let _ = same(&mut s, q, &[]);
    }
    for (q, p) in [
        ("SELECT id FROM t WHERE x > $1", vec![Value::Int(40)]),
        (
            "SELECT id FROM t WHERE g = $1 AND x < $2",
            vec![Value::Int(2), Value::Int(10)],
        ),
        (
            "SELECT id, x + $1 FROM t WHERE id < 10",
            vec![Value::Int(5)],
        ),
        ("SELECT count(*) FROM t WHERE x = $1", vec![Value::Null]),
    ] {
        let _ = same(&mut s, q, &p);
    }
}

/// Random single-table queries over the grammar above.
#[test]
fn random_queries_match_the_row_executor() {
    let dir = TempDir::new("vec-random");
    let mut s = session(&dir);
    table(&mut s, 2200);
    let mut rng = Rng::new(22);
    fn pick(r: &mut Rng, v: &[&str]) -> String {
        v[r.below(v.len() as u64) as usize].to_string()
    }
    fn int(r: &mut Rng, depth: u32) -> String {
        let cols = ["id", "g", "x", "big"];
        match if depth > 2 { r.below(2) } else { r.below(6) } {
            0 => cols[r.below(4) as usize].to_string(),
            1 => (r.below(60) as i64 - 20).to_string(),
            2 => format!(
                "({} {} {})",
                int(r, depth + 1),
                ["+", "-", "*"][r.below(3) as usize],
                int(r, depth + 1)
            ),
            3 => format!(
                "({} {} {})",
                int(r, depth + 1),
                ["/", "%"][r.below(2) as usize],
                int(r, depth + 1)
            ),
            4 => format!("coalesce({}, {})", int(r, depth + 1), int(r, depth + 1)),
            _ => format!("-{}", int(r, depth + 1)),
        }
    }
    fn cond(r: &mut Rng, depth: u32) -> String {
        match if depth > 2 { r.below(4) } else { r.below(8) } {
            0 | 1 => format!(
                "{} {} {}",
                int(r, 1),
                ["=", "<>", "<", "<=", ">", ">="][r.below(6) as usize],
                int(r, 1)
            ),
            2 => format!(
                "{} IS {}NULL",
                ["x", "s", "b"][r.below(3) as usize],
                ["", "NOT "][r.below(2) as usize]
            ),
            3 => format!(
                "s {}LIKE '{}'",
                ["", "NOT "][r.below(2) as usize],
                ["w1%", "%0", "_2%", "%"][r.below(4) as usize]
            ),
            4 => format!("({} AND {})", cond(r, depth + 1), cond(r, depth + 1)),
            5 => format!("({} OR {})", cond(r, depth + 1), cond(r, depth + 1)),
            6 => format!("NOT {}", cond(r, depth + 1)),
            _ => "b".to_string(),
        }
    }
    let mut errors = 0;
    for _ in 0..300 {
        let w = cond(&mut rng, 0);
        let q = match rng.below(4) {
            0 => format!("SELECT id, {} FROM t WHERE {w}", int(&mut rng, 0)),
            1 => format!(
                "SELECT {} , count(*), sum({}), min({}), max(s) FROM t WHERE {w} GROUP BY 1 ORDER BY 1",
                pick(&mut rng, &["g", "x % 4", "s", "b"]),
                int(&mut rng, 1),
                int(&mut rng, 1)
            ),
            2 => format!("SELECT count(*), sum({}) FROM t WHERE {w}", int(&mut rng, 0)),
            _ => format!(
                "SELECT id, {} FROM t WHERE {w} ORDER BY id LIMIT {} OFFSET {}",
                int(&mut rng, 0),
                rng.below(40),
                rng.below(30)
            ),
        };
        if same(&mut s, &q, &[]).is_err() {
            errors += 1;
        }
    }
    // Both outcomes are exercised.
    assert!(errors > 10 && errors < 250, "{errors} of 300 failed");
}

/// Text columns are one buffer per batch (`Col::Text`): empty strings,
/// multi-byte characters, NULLs, grouping, LIKE, comparisons.
#[test]
fn text_columns() {
    let dir = TempDir::new("vec-text");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE w (id BIGINT PRIMARY KEY, a TEXT, b TEXT, n BIGINT)",
    );
    let words = [
        "",
        "a",
        "ab",
        "b",
        "Ä",
        "äb",
        "日本",
        "日本語",
        "5",
        "10",
        "a%b",
        "a_b",
    ];
    let vals: Vec<String> = (0..3000)
        .map(|i| {
            let w = |k: usize| {
                if (i + k) % 9 == 4 {
                    "NULL".to_string()
                } else {
                    format!("'{}'", words[(i * (k + 3) + k) % words.len()])
                }
            };
            format!("({i}, {}, {}, {})", w(0), w(1), i % 13)
        })
        .collect();
    ok(&mut s, &format!("INSERT INTO w VALUES {}", vals.join(",")));
    for q in [
        "SELECT id FROM w WHERE a = b",
        "SELECT id FROM w WHERE a < b OR a IS NULL",
        "SELECT id FROM w WHERE a >= 'b' AND b <> ''",
        "SELECT id FROM w WHERE a = ''",
        "SELECT id FROM w WHERE a LIKE '日%' OR b LIKE '%b'",
        "SELECT id FROM w WHERE a LIKE b",
        "SELECT id FROM w WHERE a NOT LIKE 'a\\%b'",
        "SELECT id FROM w WHERE a || b LIKE '%本a%'",
        "SELECT id, a || '|' || b, length(a), upper(b) FROM w WHERE n = 3",
        "SELECT a, count(*), count(b), min(b), max(b), sum(n) FROM w GROUP BY a ORDER BY a",
        "SELECT a, b, count(*) FROM w GROUP BY a, b ORDER BY a, b",
        "SELECT a || b, count(*) FROM w GROUP BY a || b ORDER BY 1",
        "SELECT id FROM w WHERE a = 5",
        "SELECT id FROM w WHERE a = '5' OR a = '10'",
        "SELECT id FROM w WHERE n = 3 ORDER BY a DESC, id",
        "SELECT min(a), max(a), count(a) FROM w",
        "SELECT id FROM w WHERE a IN ('a', 'ab', NULL)",
        "SELECT id FROM w WHERE coalesce(a, b, 'x') = 'x'",
    ] {
        let _ = same(&mut s, q, &[]);
    }
}

/// An aggregate argument that is NULL in a whole batch, through a
/// function (not an integer column, then): the row-order path.
#[test]
fn aggregates_over_a_batch_of_nulls() {
    let dir = TempDir::new("vec-nulls");
    let mut s = session(&dir);
    ok(
        &mut s,
        "CREATE TABLE z (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, x BIGINT)",
    );
    let vals: Vec<String> = (0..2000)
        .map(|i| {
            let x = if i < 1500 {
                "NULL".to_string()
            } else {
                (i % 17).to_string()
            };
            format!("({i}, {}, {x})", i % 3)
        })
        .collect();
    ok(&mut s, &format!("INSERT INTO z VALUES {}", vals.join(",")));
    for q in [
        "SELECT sum(abs(x)), count(abs(x)), min(abs(x)), max(coalesce(x, NULL)) FROM z",
        "SELECT g, sum(abs(x)), sum(x) FROM z GROUP BY g ORDER BY g",
        "SELECT sum(abs(x)) FROM z WHERE id < 1000",
    ] {
        let _ = same(&mut s, q, &[]).unwrap();
    }
}

/// Joins (docs/loopdb/23): the first table and the hash/merge build sides
/// are read in batches, every scan decodes only the columns the plan
/// reads; the rows, their order and the first error stay the row
/// executor's.
#[test]
fn joins_read_their_leaf_scans_in_batches() {
    let dir = TempDir::new("vec-joins");
    let mut s = session(&dir);
    table(&mut s, 2500);
    // `u`: 40 rows; `y` is 0 for u.id = 7, NULL for u.id % 11 = 5.
    ok(
        &mut s,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, y BIGINT, w TEXT)",
    );
    let vals: Vec<String> = (0..40)
        .map(|i| {
            let y = match i {
                7 => "0".to_string(),
                i if i % 11 == 5 => "NULL".to_string(),
                i => (i * 3 - 20).to_string(),
            };
            format!("({i}, {y}, 'u{}')", i % 4)
        })
        .collect();
    ok(&mut s, &format!("INSERT INTO u VALUES {}", vals.join(",")));
    ok(&mut s, "ANALYZE");
    let plan = explain(&mut s, "SELECT t.id, u.w FROM t JOIN u ON u.id = t.g");
    assert!(plan.contains("batched scans"), "{plan}");
    ok(&mut s, "SET enable_vectorized = off");
    let plan = explain(&mut s, "SELECT t.id, u.w FROM t JOIN u ON u.id = t.g");
    ok(&mut s, "SET enable_vectorized = on");
    assert!(!plan.contains("batched"), "{plan}");

    let methods: &[&[&str]] = &[
        &[],
        &["SET enable_hashjoin = off", "SET enable_mergejoin = off"],
        &["SET enable_nestloop = off", "SET enable_mergejoin = off"],
        &["SET enable_nestloop = off", "SET enable_hashjoin = off"],
    ];
    let fixed = [
        // A first-table condition fails (x = 0 in row 0) ...
        "SELECT t.id, u.id FROM t JOIN u ON u.id = t.g WHERE 1000 / t.x > 1",
        // ... not when AND stops first, or LIMIT stops first.
        "SELECT t.id, u.id FROM t JOIN u ON u.id = t.g WHERE t.x <> 0 AND 1000 / t.x > 1",
        "SELECT t.id, u.w FROM t JOIN u ON u.id = t.g WHERE t.id > 0 AND 1000 / t.x > -99 LIMIT 5",
        // A later level fails first (u.id = 7 joins t.g = 7, row 7),
        // before the first-table error of row 50.
        "SELECT t.id, 1000 / u.y FROM t JOIN u ON u.id = t.g WHERE t.id > 0 AND 100 / t.x > -99",
        // A build-side filter fails.
        "SELECT t.id, u.id FROM t JOIN u ON u.id = t.g WHERE 10 / u.y > 0",
        "SELECT t.id, u.id FROM t JOIN u ON u.id = t.g WHERE u.y IS NOT NULL AND u.y <> 0 AND 10 / u.y > 0",
        // Columns read only by the output, ORDER BY, GROUP BY or a later
        // level's condition are decoded.
        "SELECT t.pad, u.w FROM t JOIN u ON u.id = t.g WHERE t.id < 30 ORDER BY t.id, u.id",
        "SELECT u.w, count(*), sum(t.x), max(t.s) FROM t JOIN u ON u.id = t.g GROUP BY u.w ORDER BY u.w",
        "SELECT t.id FROM t JOIN u ON u.id = t.g AND u.w = t.s ORDER BY t.id",
        "SELECT t.id, u.id FROM t LEFT JOIN u ON u.id = t.x WHERE t.id < 200 ORDER BY t.id",
        "SELECT t.id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.x AND u.y > 0) ORDER BY t.id",
    ];
    for set in methods {
        for stmt in *set {
            ok(&mut s, stmt);
        }
        for q in fixed {
            let _ = same(&mut s, q, &[]);
        }
        for name in ["enable_nestloop", "enable_hashjoin", "enable_mergejoin"] {
            ok(&mut s, &format!("SET {name} = on"));
        }
    }
    assert_eq!(same(&mut s, fixed[0], &[]), Err("22012".into()));
    assert!(same(&mut s, fixed[1], &[]).is_ok());
    assert!(same(&mut s, fixed[2], &[]).is_ok());
    assert_eq!(same(&mut s, fixed[3], &[]), Err("22012".into()));

    // Random two-table queries, with any join method and in either order.
    let mut rng = Rng::new(23);
    let t_conds = [
        "t.x > 3",
        "t.x IS NULL",
        "1000 / t.x > 5",
        "t.s LIKE 'w1%'",
        "t.big + t.id * 100 > 0",
        "t.b",
        "t.g < 5",
        "(t.x % 3 = 1 OR t.s IS NULL)",
    ];
    let u_conds = ["u.y > 0", "100 / u.y < 50", "u.w = 'u1'", "u.y IS NULL"];
    let joins = ["u.id = t.g", "u.id = t.x", "u.y = t.x", "u.w = t.s"];
    let mut errors = 0;
    for _ in 0..200 {
        let set = methods[rng.below(methods.len() as u64) as usize];
        for stmt in set {
            ok(&mut s, stmt);
        }
        let order = ["SET join_collapse_limit = 1", "SET join_collapse_limit = 8"];
        ok(&mut s, order[rng.below(2) as usize]);
        let mut w = vec![joins[rng.below(4) as usize].to_string()];
        for _ in 0..rng.below(3) {
            w.push(t_conds[rng.below(t_conds.len() as u64) as usize].into());
        }
        if rng.chance(50) {
            w.push(u_conds[rng.below(4) as usize].into());
        }
        let (from, where_) = if rng.chance(50) {
            ("t, u", w.join(" AND "))
        } else {
            ("u, t", w.join(" AND "))
        };
        let q = match rng.below(3) {
            0 => format!("SELECT t.id, u.id, t.x FROM {from} WHERE {where_} ORDER BY t.id, u.id"),
            1 => format!("SELECT u.w, count(*), sum(t.x) FROM {from} WHERE {where_} GROUP BY u.w ORDER BY u.w"),
            _ => format!("SELECT t.id, u.y FROM {from} WHERE {where_} LIMIT {}", rng.below(20)),
        };
        if same(&mut s, &q, &[]).is_err() {
            errors += 1;
        }
        for name in ["enable_nestloop", "enable_hashjoin", "enable_mergejoin"] {
            ok(&mut s, &format!("SET {name} = on"));
        }
    }
    assert!(errors > 10 && errors < 190, "{errors} of 200 failed");
}
