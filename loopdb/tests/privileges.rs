//! Privileges: who may run what (src/sql/authz.rs). Sessions are given an
//! identity directly here; tests in src/login_tests.rs go through a real
//! SCRAM login.

mod common;

use common::TempDir;
use loopdb::sql::{Identity, Session};
use loopdb::{Database, Options};

fn open(dir: &TempDir) -> Database {
    Database::open(dir.path().join("p.db"), Options::default()).unwrap()
}

fn user(db: &Database, name: &str) -> Session {
    Session::with_identity(
        db.clone(),
        Identity {
            name: name.into(),
            superuser: false,
            accounts: None,
        },
    )
}

fn admin(db: &Database) -> Session {
    Session::with_identity(
        db.clone(),
        Identity {
            name: "admin".into(),
            superuser: true,
            accounts: None,
        },
    )
}

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

#[track_caller]
fn denied(s: &mut Session, sql: &str) {
    match s.query(sql) {
        Ok(r) => panic!("{sql} should be denied, got {r:?}"),
        Err(e) => assert_eq!(e.sqlstate(), "42501", "{sql}: {e}"),
    }
}

#[track_caller]
fn fails(s: &mut Session, sql: &str, sqlstate: &str) {
    match s.query(sql) {
        Ok(r) => panic!("{sql} should fail, got {r:?}"),
        Err(e) => assert_eq!(e.sqlstate(), sqlstate, "{sql}: {e}"),
    }
}

fn first(s: &mut Session, sql: &str) -> String {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.last().unwrap().rows[0][0].to_pg_text().unwrap()
}

fn setup(db: &Database) {
    let mut a = admin(db);
    ok(
        &mut a,
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL);
         CREATE TABLE secrets (id BIGINT PRIMARY KEY, note TEXT);
         INSERT INTO accounts VALUES (1, 100), (2, 50);
         INSERT INTO secrets VALUES (1, 'x');",
    );
}

#[test]
fn without_authentication_everyone_is_a_superuser() {
    let dir = TempDir::new("priv-trust");
    let db = open(&dir);
    let mut s = Session::new(db);
    assert!(s.identity().superuser);
    assert_eq!(first(&mut s, "SHOW is_superuser"), "on");
    ok(&mut s, "CREATE TABLE t (a BIGINT); DROP TABLE t");
}

#[test]
fn a_user_with_no_grants_can_do_nothing() {
    let dir = TempDir::new("priv-none");
    let db = open(&dir);
    setup(&db);
    let mut bob = user(&db, "bob");
    assert_eq!(first(&mut bob, "SHOW is_superuser"), "off");
    denied(&mut bob, "SELECT * FROM accounts");
    denied(&mut bob, "INSERT INTO accounts VALUES (3, 0)");
    denied(&mut bob, "UPDATE accounts SET balance = 0");
    denied(&mut bob, "DELETE FROM accounts");
    denied(&mut bob, "EXPLAIN SELECT * FROM accounts");
    denied(&mut bob, "CREATE TABLE mine (a BIGINT)");
    // Even when it exists: IF NOT EXISTS must not tell what the user may not do.
    denied(&mut bob, "CREATE TABLE IF NOT EXISTS accounts (a BIGINT)");
    denied(&mut bob, "CREATE INDEX ix ON accounts (balance)");
    denied(&mut bob, "DROP TABLE accounts");
    denied(&mut bob, "GRANT SELECT ON accounts TO bob");
    // Statements that touch no table still work.
    ok(&mut bob, "SELECT 1 + 1");
    // A missing table is reported as missing, as in PostgreSQL.
    fails(&mut bob, "SELECT * FROM nowhere", "42P01");
}

#[test]
fn select_grant_is_per_table() {
    let dir = TempDir::new("priv-select");
    let db = open(&dir);
    setup(&db);
    ok(&mut admin(&db), "GRANT SELECT ON TABLE accounts TO reader");
    let mut r = user(&db, "reader");
    assert_eq!(first(&mut r, "SELECT sum(balance) FROM accounts"), "150");
    ok(&mut r, "EXPLAIN SELECT * FROM accounts WHERE id = 1");
    // A join needs SELECT on every table in it.
    denied(
        &mut r,
        "SELECT * FROM accounts a JOIN secrets s ON a.id = s.id",
    );
    denied(&mut r, "SELECT * FROM secrets");
    denied(&mut r, "INSERT INTO accounts VALUES (3, 0)");
    // Extended protocol: Describe must not reveal the columns either.
    let stmt = Session::parse_one("SELECT * FROM secrets").unwrap();
    assert_eq!(r.describe(&stmt).unwrap_err().sqlstate(), "42501");
}

/// PostgreSQL's rule: a statement that READS columns needs SELECT, even if
/// it only writes. Otherwise the row count of `UPDATE ... WHERE secret = x`
/// would answer questions about `secret`.
#[test]
fn writes_that_read_need_select_too() {
    let dir = TempDir::new("priv-write");
    let db = open(&dir);
    setup(&db);
    ok(
        &mut admin(&db),
        "GRANT INSERT, UPDATE, DELETE ON accounts TO writer",
    );
    let mut w = user(&db, "writer");
    ok(&mut w, "INSERT INTO accounts VALUES (3, 0)");
    ok(&mut w, "UPDATE accounts SET balance = 7");
    denied(&mut w, "INSERT INTO accounts VALUES (4, 0) RETURNING id");
    denied(&mut w, "UPDATE accounts SET balance = balance + 1");
    denied(&mut w, "UPDATE accounts SET balance = 1 WHERE id = 1");
    denied(&mut w, "UPDATE accounts SET balance = 1 RETURNING id");
    denied(&mut w, "DELETE FROM accounts WHERE id = 3");
    ok(&mut admin(&db), "GRANT SELECT ON accounts TO writer");
    ok(
        &mut w,
        "UPDATE accounts SET balance = balance + 1 WHERE id = 1",
    );
    ok(&mut w, "DELETE FROM accounts WHERE id = 3 RETURNING id");
    ok(&mut w, "DELETE FROM accounts");
    assert_eq!(first(&mut w, "SELECT count(*) FROM accounts"), "0");
}

#[test]
fn create_on_the_database_makes_owners() {
    let dir = TempDir::new("priv-owner");
    let db = open(&dir);
    setup(&db);
    let mut a = admin(&db);
    ok(&mut a, "GRANT CREATE ON DATABASE ledger TO app");
    let mut app = user(&db, "app");
    ok(
        &mut app,
        "CREATE TABLE IF NOT EXISTS journal (id BIGINT PRIMARY KEY, memo TEXT);
         INSERT INTO journal VALUES (1, 'a');
         CREATE INDEX journal_memo ON journal (memo);
         UPDATE journal SET memo = memo || 'b' RETURNING id",
    );
    // An owner still needs grants on other people's tables...
    denied(&mut app, "SELECT * FROM accounts");
    // ...and decides who may use its own.
    let mut bob = user(&db, "bob");
    denied(&mut bob, "SELECT * FROM journal");
    ok(&mut app, "GRANT SELECT ON journal TO bob");
    assert_eq!(first(&mut bob, "SELECT memo FROM journal"), "ab");
    denied(&mut bob, "GRANT SELECT ON journal TO carol"); // not the owner
    denied(&mut app, "GRANT CREATE ON DATABASE ledger TO bob"); // only a superuser
    ok(&mut app, "DROP TABLE journal");
}

#[test]
fn revoke_takes_privileges_back() {
    let dir = TempDir::new("priv-revoke");
    let db = open(&dir);
    setup(&db);
    let mut a = admin(&db);
    ok(&mut a, "GRANT ALL PRIVILEGES ON accounts TO bob");
    let mut bob = user(&db, "bob");
    ok(&mut bob, "INSERT INTO accounts VALUES (3, 1)");
    ok(&mut a, "REVOKE INSERT, DELETE ON accounts FROM bob");
    denied(&mut bob, "INSERT INTO accounts VALUES (4, 1)");
    ok(&mut bob, "UPDATE accounts SET balance = 2 WHERE id = 3");
    ok(&mut a, "REVOKE ALL ON accounts FROM bob");
    denied(&mut bob, "SELECT * FROM accounts");
    ok(&mut a, "GRANT CREATE ON DATABASE d TO bob");
    ok(&mut bob, "CREATE TABLE b1 (a BIGINT)");
    ok(&mut a, "REVOKE ALL ON DATABASE d FROM bob");
    denied(&mut bob, "CREATE TABLE b2 (a BIGINT)");
}

#[test]
fn grants_are_transactional() {
    let dir = TempDir::new("priv-txn");
    let db = open(&dir);
    setup(&db);
    let mut a = admin(&db);
    let mut bob = user(&db, "bob");
    ok(&mut a, "BEGIN; GRANT SELECT ON accounts TO bob");
    denied(&mut bob, "SELECT * FROM accounts"); // not committed yet
    ok(&mut a, "ROLLBACK");
    denied(&mut bob, "SELECT * FROM accounts");
    ok(&mut a, "BEGIN; GRANT SELECT ON accounts TO bob; COMMIT");
    ok(&mut bob, "SELECT * FROM accounts");
}

/// Otherwise a new table that happens to reuse a name would be readable by
/// whoever could read the old one.
#[test]
fn dropping_a_table_drops_its_grants() {
    let dir = TempDir::new("priv-drop");
    let db = open(&dir);
    setup(&db);
    let mut a = admin(&db);
    ok(&mut a, "GRANT SELECT ON secrets TO bob");
    ok(
        &mut a,
        "DROP TABLE secrets; CREATE TABLE secrets (id BIGINT, note TEXT);
         INSERT INTO secrets VALUES (2, 'new')",
    );
    denied(&mut user(&db, "bob"), "SELECT * FROM secrets");
}

/// Privilege keys are `table` and `user` side by side: without the length
/// prefix, table "ab" + user "c" and table "a" + user "bc" are one key.
#[test]
fn names_cannot_borrow_each_others_grants() {
    let dir = TempDir::new("priv-names");
    let db = open(&dir);
    let mut a = admin(&db);
    ok(
        &mut a,
        "CREATE TABLE a (x BIGINT); CREATE TABLE ab (x BIGINT)",
    );
    ok(&mut a, "GRANT SELECT ON a TO bc");
    ok(&mut user(&db, "bc"), "SELECT * FROM a");
    denied(&mut user(&db, "c"), "SELECT * FROM ab");
    ok(
        &mut a,
        r#"CREATE TABLE "a""b" (x BIGINT); GRANT SELECT ON "a""b" TO "x y""""#,
    );
    ok(&mut user(&db, "x y\""), r#"SELECT * FROM "a""b""#);
    denied(&mut user(&db, "x y"), r#"SELECT * FROM "a""b""#);
}

#[test]
fn grant_syntax() {
    let dir = TempDir::new("priv-syntax");
    let db = open(&dir);
    setup(&db);
    let mut a = admin(&db);
    fails(&mut a, "GRANT CREATE ON accounts TO bob", "0LP01");
    fails(&mut a, "GRANT SELECT ON DATABASE d TO bob", "0LP01");
    fails(&mut a, "GRANT SELECT ON accounts TO PUBLIC", "0A000");
    fails(&mut a, "GRANT SELECT ON nowhere TO bob", "42P01");
    fails(&mut a, "GRANT SELECT ON accounts", "42601");
    fails(&mut a, "REVOKE SELECT ON accounts TO bob", "42601");
    fails(&mut a, "EXPLAIN GRANT SELECT ON accounts TO bob", "0A000");
    ok(&mut a, "GRANT SELECT ON accounts, secrets TO bob, carol");
    ok(
        &mut user(&db, "carol"),
        "SELECT * FROM accounts JOIN secrets ON accounts.id = secrets.id",
    );
    // Unquoted names fold to lower case, as everywhere in SQL.
    ok(&mut a, "GRANT SELECT ON accounts TO Dave");
    ok(&mut user(&db, "dave"), "SELECT * FROM accounts");
}

/// A denied statement inside a transaction aborts it, like any error.
#[test]
fn a_denied_statement_aborts_the_transaction() {
    let dir = TempDir::new("priv-abort");
    let db = open(&dir);
    setup(&db);
    ok(&mut admin(&db), "GRANT SELECT, INSERT ON accounts TO bob");
    let mut bob = user(&db, "bob");
    ok(&mut bob, "BEGIN; INSERT INTO accounts VALUES (9, 9)");
    denied(&mut bob, "DELETE FROM accounts");
    fails(&mut bob, "SELECT 1", "25P02");
    ok(&mut bob, "ROLLBACK");
    assert_eq!(
        first(&mut bob, "SELECT count(*) FROM accounts WHERE id = 9"),
        "0"
    );
}

/// Owners and grants are in the catalog, so they survive a restart.
#[test]
fn reopened_database_keeps_owners_and_grants() {
    let dir = TempDir::new("priv-reopen");
    {
        let db = open(&dir);
        setup(&db);
        ok(
            &mut admin(&db),
            "GRANT CREATE ON DATABASE d TO app; GRANT SELECT ON accounts TO bob",
        );
        ok(&mut user(&db, "app"), "CREATE TABLE owned (a BIGINT)");
    }
    let db = open(&dir);
    ok(&mut user(&db, "bob"), "SELECT * FROM accounts");
    ok(&mut user(&db, "app"), "DROP TABLE owned");
    denied(&mut user(&db, "app"), "DROP TABLE accounts");
}

/// A subquery reads its table: SELECT on it is needed, in a SELECT and
/// in a DML statement (docs/loopdb/21). Otherwise `WHERE EXISTS (SELECT
/// 1 FROM secret WHERE ...)` would answer questions about `secret`.
#[test]
fn subqueries_need_select_on_their_tables() {
    let dir = TempDir::new("priv-subquery");
    let db = open(&dir);
    let mut a = admin(&db);
    ok(&mut a, "CREATE TABLE pub (id BIGINT PRIMARY KEY, n BIGINT)");
    ok(
        &mut a,
        "CREATE TABLE secret (id BIGINT PRIMARY KEY, v BIGINT)",
    );
    ok(&mut a, "INSERT INTO pub VALUES (1, 1), (2, 2)");
    ok(&mut a, "INSERT INTO secret VALUES (1, 42)");
    ok(&mut a, "GRANT SELECT, UPDATE, DELETE ON pub TO eve");
    let mut eve = user(&db, "eve");
    ok(&mut eve, "SELECT id FROM pub WHERE n > 0");
    for q in [
        "SELECT id FROM pub WHERE EXISTS (SELECT 1 FROM secret WHERE secret.v = 42)",
        "SELECT id FROM pub WHERE id NOT IN (SELECT id FROM secret)",
        "SELECT id FROM pub WHERE n IN (SELECT id FROM secret WHERE v > 40) AND id > 0",
        "SELECT (SELECT v FROM secret) FROM pub",
        "UPDATE pub SET n = 0 WHERE EXISTS (SELECT 1 FROM secret WHERE v = 42)",
        "DELETE FROM pub WHERE id IN (SELECT id FROM secret)",
        "EXPLAIN SELECT id FROM pub WHERE EXISTS (SELECT 1 FROM secret)",
    ] {
        denied(&mut eve, q);
    }
    ok(&mut a, "GRANT SELECT ON secret TO eve");
    ok(
        &mut eve,
        "SELECT id FROM pub WHERE EXISTS (SELECT 1 FROM secret WHERE secret.v = 42)",
    );
}

/// Subqueries in FROM and WITH queries read their tables too (docs/loopdb/24);
/// a WITH name is not a table, and hides the table of that name only
/// where it is visible.
#[test]
fn from_and_with_subqueries_need_select_on_their_tables() {
    let dir = TempDir::new("priv-with");
    let db = open(&dir);
    let mut a = admin(&db);
    ok(&mut a, "CREATE TABLE pub (id BIGINT PRIMARY KEY, n BIGINT)");
    ok(
        &mut a,
        "CREATE TABLE secret (id BIGINT PRIMARY KEY, v BIGINT)",
    );
    ok(&mut a, "INSERT INTO pub VALUES (1, 1), (2, 2)");
    ok(&mut a, "INSERT INTO secret VALUES (1, 42)");
    ok(&mut a, "GRANT SELECT ON pub TO eve");
    let mut eve = user(&db, "eve");
    for q in [
        "SELECT * FROM (SELECT v FROM secret) AS d",
        "SELECT * FROM pub JOIN (SELECT id FROM secret) AS d ON d.id = pub.id",
        "WITH c AS (SELECT v FROM secret) SELECT * FROM c",
        // Unused, still checked.
        "WITH c AS (SELECT v FROM secret) SELECT * FROM pub",
        "WITH c AS (SELECT 1 AS v), d AS (SELECT v FROM secret) SELECT * FROM c",
        "SELECT id FROM pub WHERE n IN (WITH c AS (SELECT id FROM secret) SELECT id FROM c)",
        "SELECT (SELECT count(*) FROM (SELECT * FROM secret) AS d) FROM pub",
        // A WITH name inside a subquery does not hide the outer FROM's table.
        "SELECT * FROM secret WHERE EXISTS (WITH secret AS (SELECT 1 AS v) SELECT 1 FROM secret)",
        // Nor does a later name hide an earlier one's table.
        "WITH c AS (SELECT v FROM secret), secret AS (SELECT 1 AS v) SELECT * FROM c",
    ] {
        denied(&mut eve, q);
    }
    // A WITH name called like a table reads no table.
    for q in [
        "WITH secret AS (SELECT n FROM pub) SELECT * FROM secret",
        "WITH secret AS (SELECT n FROM pub) SELECT * FROM pub WHERE EXISTS (SELECT 1 FROM secret)",
        "WITH secret AS (SELECT n FROM pub), c AS (SELECT * FROM secret) SELECT * FROM c",
    ] {
        ok(&mut eve, q);
    }
}
