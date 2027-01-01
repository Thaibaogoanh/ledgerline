//! End-to-end tests of the SQL layer through `Session`.

mod common;

use std::collections::BTreeMap;

use common::{Rng, TempDir};
use loopdb::sql::{Outcome, Session, Value};
use loopdb::{Database, Options};

fn open(dir: &TempDir) -> Database {
    Database::open(dir.path().join("t.db"), Options::default()).unwrap()
}

/// Run SQL, return the rows of the last statement as text cells.
fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let res = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    res.last()
        .unwrap()
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                .collect()
        })
        .collect()
}

fn one(s: &mut Session, sql: &str) -> String {
    let r = rows(s, sql);
    assert_eq!(r.len(), 1, "{sql}: {r:?}");
    r[0][0].clone()
}

fn tag(s: &mut Session, sql: &str) -> String {
    match &s
        .query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .last()
        .unwrap()
        .tag
    {
        Outcome::Command(t) => t.clone(),
        Outcome::Empty => "EMPTY".into(),
    }
}

fn err(s: &mut Session, sql: &str) -> &'static str {
    match s.query(sql) {
        Ok(r) => panic!("{sql} should fail, got {r:?}"),
        Err(e) => e.sqlstate(),
    }
}

fn ledger(s: &mut Session) {
    s.query(
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, frozen BOOLEAN);
         CREATE TABLE entries (account_id BIGINT, entry_id BIGINT, amount BIGINT NOT NULL, memo TEXT,
                               PRIMARY KEY (account_id, entry_id));
         INSERT INTO accounts VALUES (1, 'alice', false), (2, 'bob', false), (3, 'carol', true);
         INSERT INTO entries VALUES (1, 1, 100, 'deposit'), (1, 2, -30, 'buy'), (2, 1, 50, NULL),
                                    (2, 2, 25, 'sell'), (2, 3, -5, 'fee');",
    )
    .unwrap();
}

#[test]
fn basic_select_where_order_limit() {
    let dir = TempDir::new("sql-basic");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, owner FROM accounts WHERE NOT frozen ORDER BY owner DESC"
        ),
        vec![vec!["2", "bob"], vec!["1", "alice"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT amount * 2 AS dbl, upper(memo) FROM entries WHERE account_id = 2 ORDER BY 1 LIMIT 2"),
        vec![vec!["-10", "FEE"], vec!["50", "SELL"]]
    );
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM entries WHERE memo IS NULL"),
        "1"
    );
    assert_eq!(one(&mut s, "SELECT count(memo) FROM entries"), "4");
    assert_eq!(one(&mut s, "SELECT 1 + 2 * 3"), "7");
    assert_eq!(one(&mut s, "SELECT coalesce(NULL, 'x' || 1)"), "x1");
    assert_eq!(
        rows(&mut s, "SELECT * FROM entries LIMIT 2 OFFSET 3"),
        vec![vec!["2", "2", "25", "sell"], vec!["2", "3", "-5", "fee"]]
    );
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM entries WHERE memo LIKE '%e%'"),
        "3"
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM entries WHERE amount BETWEEN -5 AND 50"
        ),
        "3"
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM entries WHERE account_id IN (2, 9) AND entry_id <> 1"
        ),
        "2"
    );
    // Untyped literal compared with an integer column ('2' → 2).
    assert_eq!(
        one(&mut s, "SELECT owner FROM accounts WHERE id = '2'"),
        "bob"
    );
}

#[test]
fn three_valued_logic() {
    let dir = TempDir::new("sql-3vl");
    let mut s = Session::new(open(&dir));
    assert_eq!(one(&mut s, "SELECT NULL = NULL"), "NULL");
    assert_eq!(one(&mut s, "SELECT NULL AND false"), "f");
    assert_eq!(one(&mut s, "SELECT NULL OR true"), "t");
    assert_eq!(one(&mut s, "SELECT 1 IN (2, NULL)"), "NULL");
    assert_eq!(one(&mut s, "SELECT 1 NOT IN (1, NULL)"), "f");
    assert_eq!(one(&mut s, "SELECT NOT (NULL::boolean)"), "NULL");
    assert_eq!(one(&mut s, "SELECT -7 / 2"), "-3"); // truncates toward zero
    assert_eq!(one(&mut s, "SELECT -7 % 2"), "-1");
    assert_eq!(err(&mut s, "SELECT 1 / 0"), "22012");
    assert_eq!(err(&mut s, "SELECT 9223372036854775807 + 1"), "22003");
}

#[test]
fn aggregates_group_by_having() {
    let dir = TempDir::new("sql-agg");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    assert_eq!(
        rows(
            &mut s,
            "SELECT account_id, sum(amount) AS balance, count(*) n, min(memo), max(amount)
             FROM entries GROUP BY account_id HAVING sum(amount) > 0 ORDER BY balance DESC"
        ),
        vec![
            vec!["1", "70", "2", "buy", "100"],
            vec!["2", "70", "3", "fee", "50"]
        ]
    );
    // Aggregate over an empty input still returns one row.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(amount) FROM entries WHERE amount > 1000"
        ),
        vec![vec!["0", "NULL"]]
    );
    // GROUP BY on an empty input returns no rows.
    assert!(rows(
        &mut s,
        "SELECT account_id, count(*) FROM entries WHERE amount > 1000 GROUP BY account_id"
    )
    .is_empty());
    assert_eq!(
        err(
            &mut s,
            "SELECT account_id, amount FROM entries GROUP BY account_id"
        ),
        "42803"
    );
    assert_eq!(
        err(&mut s, "SELECT count(*) FROM entries WHERE sum(amount) > 0"),
        "42803"
    );
    assert_eq!(one(&mut s, "SELECT sum(amount) FROM entries"), "140");
}

#[test]
fn count_distinct_and_substr() {
    let dir = TempDir::new("sql-distinct");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    ok_all(
        &mut s,
        "INSERT INTO entries VALUES (3, 1, 100, 'buy'), (3, 2, 7, NULL)",
    );
    // NULLs are not counted; equal values once; per group too.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(DISTINCT amount), count(DISTINCT memo), count(memo) FROM entries"
        ),
        vec![vec!["6", "4", "5"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT account_id, count(DISTINCT memo) FROM entries GROUP BY account_id ORDER BY 1"
        ),
        vec![vec!["1", "2"], vec!["2", "2"], vec!["3", "1"]]
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT count(DISTINCT amount) FROM entries WHERE amount > 1000"
        ),
        "0"
    );
    // The same rows with the vectorized executor off.
    s.query("SET enable_vectorized = off").unwrap();
    assert_eq!(one(&mut s, "SELECT count(DISTINCT memo) FROM entries"), "4");
    s.query("SET enable_vectorized = on").unwrap();
    // A column named distinct is still a column.
    ok_all(
        &mut s,
        "CREATE TABLE d (\"distinct\" BIGINT); INSERT INTO d VALUES (1), (1)",
    );
    assert_eq!(one(&mut s, "SELECT count(distinct) FROM d"), "2");
    assert_eq!(
        err(&mut s, "SELECT sum(DISTINCT amount) FROM entries"),
        "0A000"
    );
    assert_eq!(
        err(&mut s, "SELECT lower(DISTINCT memo) FROM entries"),
        "42809"
    );

    // substr as in PostgreSQL: from 1; a start before 1 counts toward the
    // length; past the end is empty; characters, not bytes.
    for (sql, want) in [
        ("substr('hello', 2, 3)", "ell"),
        ("substr('hello', 2)", "ello"),
        ("substr('hello', 0, 3)", "he"),
        ("substr('hello', -5, 7)", "h"),
        ("substr('hello', -5, 2)", ""),
        ("substr('hello', 9)", ""),
        ("substr('hello', 1, 0)", ""),
        ("substring('1994-01-01', 1, 4)", "1994"),
        ("substr('héllo', 2, 2)", "él"),
        ("substr(NULL, 1, 2) IS NULL", "t"),
        ("substr('abc', NULL) IS NULL", "t"),
    ] {
        assert_eq!(one(&mut s, &format!("SELECT {sql}")), want, "{sql}");
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT substr(memo, 1, 1), count(*) FROM entries WHERE memo IS NOT NULL
             GROUP BY substr(memo, 1, 1) ORDER BY 1"
        ),
        vec![
            vec!["b", "2"],
            vec!["d", "1"],
            vec!["f", "1"],
            vec!["s", "1"]
        ]
    );
    assert_eq!(err(&mut s, "SELECT substr('abc', 1, -1)"), "22011");
    assert_eq!(err(&mut s, "SELECT substr('abc')"), "42883");
    assert_eq!(err(&mut s, "SELECT substr('abc', 'x')"), "22P02");
    // Parameters take the argument types: text, then integers.
    let d = s
        .describe(&Session::parse_one("SELECT substr($1, $2, $3)").unwrap())
        .unwrap();
    use loopdb::sql::DataType::{Int, Text};
    assert_eq!(d.params, vec![Some(Text), Some(Int), Some(Int)]);
    let r = s
        .query_with(
            "SELECT substr($1, $2, $3)",
            &[Value::Text("abcdef".into()), Value::Int(3), Value::Int(2)],
        )
        .unwrap();
    assert_eq!(r[0].rows, vec![vec![Value::Text("cd".into())]]);
}

fn ok_all(s: &mut Session, sql: &str) {
    s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn joins() {
    let dir = TempDir::new("sql-join");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    assert_eq!(
        rows(
            &mut s,
            "SELECT a.owner, sum(e.amount) FROM accounts a JOIN entries e ON e.account_id = a.id
             GROUP BY a.owner ORDER BY a.owner"
        ),
        vec![vec!["alice", "70"], vec!["bob", "70"]]
    );
    // LEFT JOIN keeps carol with NULLs; WHERE on the inner side runs after null-extension.
    assert_eq!(
        rows(
            &mut s,
            "SELECT a.owner, e.amount FROM accounts a LEFT JOIN entries e ON e.account_id = a.id AND e.amount > 40
             ORDER BY a.id"
        ),
        vec![vec!["alice", "100"], vec!["bob", "50"], vec!["carol", "NULL"]]
    );
    assert_eq!(
        rows(&mut s, "SELECT a.owner FROM accounts a LEFT JOIN entries e ON e.account_id = a.id WHERE e.account_id IS NULL"),
        vec![vec!["carol"]]
    );
    assert_eq!(one(&mut s, "SELECT count(*) FROM accounts, entries"), "15");
    assert_eq!(
        err(&mut s, "SELECT id FROM accounts a, accounts b"),
        "42702"
    );
    // Index nested loop: the inner side is probed through its primary key.
    // Forced: without ANALYZE both tables are assumed 1,000 rows, and then
    // a merge join (both scans already in key order) is cheaper. The
    // planner joins `entries` first (docs/loopdb/19): one `accounts`
    // primary-key lookup per entry is cheaper than a prefix range of
    // `entries` per account.
    tag(&mut s, "SET enable_hashjoin = off");
    tag(&mut s, "SET enable_mergejoin = off");
    let plan = rows(
        &mut s,
        "EXPLAIN SELECT * FROM accounts a JOIN entries e ON e.account_id = a.id",
    );
    let text = plan
        .iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Nested Loop")
            && text.contains(
                "Index Scan using accounts_pkey on accounts a  (cond: id = e.account_id)"
            ),
        "{text}"
    );
}

#[test]
fn access_paths_and_sort_elimination() {
    let dir = TempDir::new("sql-access");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    let explain = |s: &mut Session, q: &str| {
        rows(s, &format!("EXPLAIN {q}"))
            .into_iter()
            .map(|r| r[0].clone())
            .collect::<Vec<_>>()
            .join("\n")
    };

    let p = explain(
        &mut s,
        "SELECT * FROM entries WHERE account_id = 2 AND entry_id >= 2",
    );
    assert!(
        p.contains("Index Scan using entries_pkey") && p.contains("entry_id >= 2"),
        "{p}"
    );
    let p = explain(&mut s, "SELECT * FROM entries WHERE amount > 0");
    assert!(p.contains("Seq Scan on entries"), "{p}");
    // ORDER BY the primary key needs no sort; DESC does.
    assert!(!explain(&mut s, "SELECT * FROM accounts ORDER BY id LIMIT 1").contains("Sort"));
    assert!(explain(&mut s, "SELECT * FROM accounts ORDER BY id DESC").contains("Sort"));

    // Secondary index: created after the data (backfill), then used.
    s.query("CREATE INDEX entries_by_memo ON entries (memo)")
        .unwrap();
    let p = explain(&mut s, "SELECT amount FROM entries WHERE memo = 'fee'");
    assert!(p.contains("Index Scan using entries_by_memo"), "{p}");
    assert_eq!(
        one(&mut s, "SELECT amount FROM entries WHERE memo = 'fee'"),
        "-5"
    );
    // Ranges must return exactly the rows a full scan would.
    for (q, n) in [
        ("entry_id > 1", "3"),
        ("entry_id >= 1 AND entry_id < 3", "4"),
        ("entry_id <= 2", "4"),
        ("entry_id < 1", "0"),
    ] {
        assert_eq!(
            one(
                &mut s,
                &format!("SELECT count(*) FROM entries WHERE account_id IN (1, 2) AND {q}")
            ),
            n,
            "{q}"
        );
    }
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM entries WHERE account_id = 2 AND entry_id > 1"
        ),
        "2"
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM entries WHERE account_id = NULL"
        ),
        "0"
    );
}

#[test]
fn constraints_and_upserts() {
    let dir = TempDir::new("sql-constraints");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    assert_eq!(
        err(&mut s, "INSERT INTO accounts VALUES (1, 'dup', false)"),
        "23505"
    );
    assert_eq!(err(&mut s, "INSERT INTO accounts (id) VALUES (9)"), "23502");
    assert_eq!(
        err(&mut s, "INSERT INTO accounts VALUES (NULL, 'x', false)"),
        "23502"
    );
    // Statement atomicity: the failed multi-row insert left nothing behind.
    assert_eq!(
        err(
            &mut s,
            "INSERT INTO accounts VALUES (7, 'x', false), (1, 'dup', false)"
        ),
        "23505"
    );
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM accounts WHERE id = 7"),
        "0"
    );

    assert_eq!(tag(&mut s, "INSERT INTO accounts VALUES (1, 'dup', false), (4, 'dan', false) ON CONFLICT DO NOTHING"), "INSERT 0 1");
    s.query("CREATE UNIQUE INDEX accounts_owner ON accounts (owner)")
        .unwrap();
    assert_eq!(
        err(&mut s, "INSERT INTO accounts VALUES (5, 'alice', false)"),
        "23505"
    );
    assert_eq!(
        err(&mut s, "UPDATE accounts SET owner = 'bob' WHERE id = 1"),
        "23505"
    );
    assert_eq!(
        err(
            &mut s,
            "CREATE UNIQUE INDEX entries_acct ON entries (account_id)"
        ),
        "23505"
    );
    // RETURNING + primary key change keeps indexes consistent.
    assert_eq!(
        rows(
            &mut s,
            "UPDATE accounts SET id = id + 100 WHERE owner = 'dan' RETURNING id, owner"
        ),
        vec![vec!["104", "dan"]]
    );
    assert_eq!(
        one(&mut s, "SELECT id FROM accounts WHERE owner = 'dan'"),
        "104"
    );
    assert_eq!(
        rows(
            &mut s,
            "DELETE FROM accounts WHERE id > 100 RETURNING owner"
        ),
        vec![vec!["dan"]]
    );
    assert!(rows(&mut s, "SELECT id FROM accounts WHERE owner = 'dan'").is_empty());
    assert_eq!(
        tag(
            &mut s,
            "UPDATE entries SET amount = amount + 1 WHERE account_id = 2"
        ),
        "UPDATE 3"
    );
    assert_eq!(one(&mut s, "SELECT sum(amount) FROM entries"), "143");

    // A table without a primary key uses hidden row ids; duplicates allowed.
    s.query("CREATE TABLE log (msg TEXT); INSERT INTO log VALUES ('a'), ('a'); INSERT INTO log VALUES ('b')").unwrap();
    assert_eq!(one(&mut s, "SELECT count(*) FROM log WHERE msg = 'a'"), "2");
    assert_eq!(err(&mut s, "CREATE TABLE log (x BIGINT)"), "42P07");
    assert_eq!(
        tag(&mut s, "CREATE TABLE IF NOT EXISTS log (x BIGINT)"),
        "CREATE TABLE"
    );
    assert_eq!(err(&mut s, "SELECT nope FROM log"), "42703");
    assert_eq!(err(&mut s, "SELECT * FROM nope"), "42P01");
    s.query("DROP TABLE log").unwrap();
    assert_eq!(err(&mut s, "SELECT * FROM log"), "42P01");
}

#[test]
fn transactions_follow_postgres_semantics() {
    let dir = TempDir::new("sql-txn");
    let db = open(&dir);
    let mut s = Session::new(db.clone());
    ledger(&mut s);

    // ROLLBACK discards both data and DDL.
    s.query("BEGIN; INSERT INTO accounts VALUES (10, 'eve', false); CREATE TABLE tmp (x BIGINT)")
        .unwrap();
    assert_eq!(s.status(), b'T');
    s.query("ROLLBACK").unwrap();
    assert_eq!(one(&mut s, "SELECT count(*) FROM accounts"), "3");
    assert_eq!(err(&mut s, "SELECT * FROM tmp"), "42P01");

    // An error aborts the transaction: everything else is refused (25P02)
    // until ROLLBACK, and COMMIT turns into ROLLBACK.
    s.query("BEGIN; INSERT INTO accounts VALUES (11, 'fay', false)")
        .unwrap();
    assert_eq!(
        err(&mut s, "INSERT INTO accounts VALUES (1, 'dup', false)"),
        "23505"
    );
    assert_eq!(s.status(), b'E');
    assert_eq!(err(&mut s, "SELECT 1"), "25P02");
    assert_eq!(tag(&mut s, "COMMIT"), "ROLLBACK");
    assert_eq!(s.status(), b'I');
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM accounts WHERE id = 11"),
        "0"
    );

    // Snapshot isolation: a reader inside BEGIN does not see later commits.
    let mut reader = Session::new(db.clone());
    reader.query("BEGIN").unwrap();
    assert_eq!(one(&mut reader, "SELECT count(*) FROM accounts"), "3");
    s.query("INSERT INTO accounts VALUES (12, 'gus', false)")
        .unwrap();
    assert_eq!(one(&mut reader, "SELECT count(*) FROM accounts"), "3");
    // ...and it may not write on top of the stale snapshot: 40001.
    assert_eq!(
        err(
            &mut reader,
            "UPDATE accounts SET frozen = true WHERE id = 1"
        ),
        "40001"
    );
    reader.query("ROLLBACK").unwrap();
    assert_eq!(one(&mut reader, "SELECT count(*) FROM accounts"), "4");

    // A write right after BEGIN, with no concurrent commit, succeeds.
    reader
        .query("BEGIN; UPDATE accounts SET frozen = true WHERE id = 1; COMMIT")
        .unwrap();
    assert_eq!(one(&mut s, "SELECT frozen FROM accounts WHERE id = 1"), "t");
}

#[test]
fn parameters_are_typed_from_context() {
    let dir = TempDir::new("sql-params");
    let mut s = Session::new(open(&dir));
    ledger(&mut s);
    let stmt =
        Session::parse_one("SELECT owner FROM accounts WHERE id = $1 AND owner LIKE $2 LIMIT $3")
            .unwrap();
    let d = s.describe(&stmt).unwrap();
    use loopdb::sql::DataType::*;
    assert_eq!(d.params, vec![Some(Int), Some(Text), Some(Int)]);
    assert_eq!(d.columns[0].name, "owner");
    let r = s
        .query_with(
            "SELECT owner FROM accounts WHERE id = $1 AND owner LIKE $2 LIMIT $3",
            &[Value::Int(2), Value::Text("b%".into()), Value::Int(5)],
        )
        .unwrap();
    assert_eq!(r[0].rows, vec![vec![Value::Text("bob".into())]]);
    let d = s
        .describe(&Session::parse_one("INSERT INTO entries VALUES ($1, $2, $3, $4)").unwrap())
        .unwrap();
    assert_eq!(d.params, vec![Some(Int), Some(Int), Some(Int), Some(Text)]);
    assert_eq!(
        Session::parse_one("SELECT 1; SELECT 2")
            .unwrap_err()
            .sqlstate(),
        "42601"
    );
}

#[test]
fn data_survives_reopen() {
    let dir = TempDir::new("sql-reopen");
    {
        let mut s = Session::new(open(&dir));
        ledger(&mut s);
        s.query("CREATE INDEX by_amount ON entries (amount); CREATE TABLE log (m TEXT); INSERT INTO log VALUES ('x')")
            .unwrap();
    }
    let mut s = Session::new(open(&dir));
    assert_eq!(
        one(&mut s, "SELECT sum(amount) FROM entries WHERE amount > 0"),
        "175"
    );
    assert!(
        rows(&mut s, "EXPLAIN SELECT * FROM entries WHERE amount = 25")[0][0].contains("by_amount")
    );
    s.query("INSERT INTO log VALUES ('y')").unwrap(); // hidden row id continues, no clash
    assert_eq!(one(&mut s, "SELECT count(*) FROM log"), "2");
}

/// Random operations against a BTreeMap model, checked through both the
/// primary key and a secondary index (catches index maintenance bugs).
#[test]
fn randomized_against_model() {
    for seed in 1..=4u64 {
        let dir = TempDir::new("sql-model");
        let mut s = Session::new(open(&dir));
        s.query("CREATE TABLE kv (k BIGINT PRIMARY KEY, grp BIGINT NOT NULL, v TEXT); CREATE INDEX kv_grp ON kv (grp)")
            .unwrap();
        let mut model: BTreeMap<i64, (i64, String)> = BTreeMap::new();
        let mut rng = Rng::new(seed);
        for step in 0..600 {
            let k = rng.below(200) as i64 - 50;
            let g = rng.below(8) as i64;
            let v = format!("v{}", rng.below(1000));
            match rng.below(10) {
                0..=4 => {
                    let r = s.query(&format!(
                        "INSERT INTO kv VALUES ({k}, {g}, '{v}') ON CONFLICT DO NOTHING"
                    ));
                    r.unwrap();
                    model.entry(k).or_insert((g, v));
                }
                5..=6 => {
                    s.query(&format!("UPDATE kv SET grp = {g}, v = '{v}' WHERE k = {k}"))
                        .unwrap();
                    if let Some(e) = model.get_mut(&k) {
                        *e = (g, v);
                    }
                }
                7 => {
                    s.query(&format!("DELETE FROM kv WHERE grp = {g} AND k < {k}"))
                        .unwrap();
                    model.retain(|mk, (mg, _)| !(*mg == g && *mk < k));
                }
                _ => {
                    let r = s.query(&format!("UPDATE kv SET k = k + 1000 WHERE k = {k}"));
                    match model.get(&k).cloned() {
                        Some(_) if model.contains_key(&(k + 1000)) => {
                            assert_eq!(r.unwrap_err().sqlstate(), "23505");
                        }
                        Some(e) => {
                            r.unwrap();
                            model.remove(&k);
                            model.insert(k + 1000, e);
                        }
                        None => {
                            r.unwrap();
                        }
                    }
                }
            }
            if step % 50 == 49 {
                let got = rows(&mut s, "SELECT k, grp, v FROM kv ORDER BY k");
                let want: Vec<Vec<String>> = model
                    .iter()
                    .map(|(k, (g, v))| vec![k.to_string(), g.to_string(), v.clone()])
                    .collect();
                assert_eq!(got, want, "seed {seed} step {step}");
                for g in 0..8 {
                    let got = one(&mut s, &format!("SELECT count(*) FROM kv WHERE grp = {g}"));
                    let want = model.values().filter(|(mg, _)| *mg == g).count();
                    assert_eq!(
                        got,
                        want.to_string(),
                        "index on grp, seed {seed} step {step}"
                    );
                }
            }
        }
    }
}

#[test]
fn case_expressions() {
    let dir = TempDir::new("case");
    let mut s = Session::new(open(&dir));
    s.query(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT, s TEXT);
         INSERT INTO t VALUES (1, 5, 'a'), (2, -3, 'b'), (3, NULL, NULL), (4, 0, 'a')",
    )
    .unwrap();
    let col = |s: &mut Session, sql: &str| -> Vec<String> {
        rows(s, sql).into_iter().map(|r| r.join("|")).collect()
    };
    // Searched CASE: first TRUE branch; NULL conditions are not TRUE.
    assert_eq!(
        col(
            &mut s,
            "SELECT CASE WHEN x > 0 THEN 'pos' WHEN x < 0 THEN 'neg' ELSE 'zero or null' END FROM t ORDER BY id"
        ),
        ["pos", "neg", "zero or null", "zero or null"]
    );
    // No ELSE: NULL.
    assert_eq!(
        col(
            &mut s,
            "SELECT CASE WHEN x > 0 THEN x END FROM t ORDER BY id"
        ),
        ["5", "NULL", "NULL", "NULL"]
    );
    // Simple CASE compares with `=`: NULL matches nothing.
    assert_eq!(
        col(
            &mut s,
            "SELECT CASE s WHEN 'a' THEN 1 WHEN NULL THEN 2 ELSE 3 END FROM t ORDER BY id"
        ),
        ["1", "3", "3", "1"]
    );
    // Only the branch taken is evaluated: no division by zero.
    assert_eq!(
        col(
            &mut s,
            "SELECT CASE WHEN x = 0 THEN 0 ELSE 100 / x END FROM t ORDER BY id"
        ),
        ["20", "-33", "NULL", "0"]
    );
    assert_eq!(err(&mut s, "SELECT CASE WHEN TRUE THEN 1 / 0 END"), "22012");
    // Inside and around aggregates (TPC-H Q12, Q14).
    assert_eq!(
        col(
            &mut s,
            "SELECT s, sum(CASE WHEN x > 0 THEN 1 ELSE 0 END), count(*) FROM t GROUP BY s ORDER BY s"
        ),
        ["a|1|2", "b|0|1", "NULL|0|1"]
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT CASE WHEN sum(x) > 0 THEN 'up' ELSE 'down' END FROM t"
        ),
        "up"
    );
    assert_eq!(
        col(
            &mut s,
            "SELECT id FROM t WHERE CASE WHEN s = 'a' THEN x >= 0 ELSE FALSE END ORDER BY id"
        ),
        ["1", "4"]
    );
    // Parameters take the branches' type.
    let r = s
        .query_with(
            "SELECT CASE WHEN x > $1 THEN $2 ELSE x END FROM t ORDER BY id",
            &[Value::Int(0), Value::Int(99)],
        )
        .unwrap();
    let got: Vec<_> = r[0].rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        got,
        [Value::Int(99), Value::Int(-3), Value::Null, Value::Int(0)]
    );
    // Branches of two types, a missing WHEN or END.
    assert_eq!(
        err(&mut s, "SELECT CASE WHEN x > 0 THEN 1 ELSE 'a' END FROM t"),
        "42804"
    );
    assert_eq!(err(&mut s, "SELECT CASE ELSE 1 END"), "42601");
    assert_eq!(err(&mut s, "SELECT CASE 1 END"), "42601");
    assert_eq!(err(&mut s, "SELECT CASE WHEN TRUE THEN 1"), "42601");
    // Folded when the conditions are constants.
    let plan = col(&mut s, "EXPLAIN SELECT id FROM t WHERE CASE WHEN 1 = 2 THEN x > 0 WHEN TRUE THEN x < 0 ELSE s = 'a' END").join("\n");
    assert!(plan.contains("x < 0") && !plan.contains("CASE"), "{plan}");
}
