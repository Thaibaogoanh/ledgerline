// JDBC compatibility check: the real PostgreSQL driver against loopdb-server.
//
//   cargo run --release --bin loopdb-server -- --data /tmp/jdbc.db &
//   java -cp postgresql-42.7.7.jar tests/jdbc/JdbcSmoke.java [port]
//
// Exercises what the back-office will use: prepared statements with typed
// parameters (extended protocol), explicit transactions, getGeneratedKeys-free
// RETURNING, batch inserts, SQLSTATE on constraint errors, binary transfer
// after the prepare threshold, and connection validation.

import java.sql.*;

public class JdbcSmoke {
    static int checks = 0;

    static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError("FAILED: " + what);
        checks++;
    }

    public static void main(String[] args) throws Exception {
        String port = args.length > 0 ? args[0] : "5433";
        // prepareThreshold=1: switch to server-side named statements (and
        // binary results for int8/bool) right away instead of after 5 runs.
        // LOOPDB_JDBC_PARAMS: more URL parameters, e.g. "&sslmode=verify-full&sslrootcert=ca.crt"
        // through loopdb-tls (tests/psql/tls_smoke.sh).
        String url = "jdbc:postgresql://127.0.0.1:" + port + "/ledger?prepareThreshold=1"
                + System.getenv().getOrDefault("LOOPDB_JDBC_PARAMS", "");
        // Against a server with --auth-file, set LOOPDB_USER and LOOPDB_PASSWORD.
        String user = System.getenv().getOrDefault("LOOPDB_USER", "app");
        String password = System.getenv().getOrDefault("LOOPDB_PASSWORD", "unused");
        try (Connection c = DriverManager.getConnection(url, user, password)) {
            check(c.isValid(2), "isValid (empty query)");
            String v = c.getMetaData().getDatabaseProductVersion();
            check(v.startsWith("16"), "server_version parsed: " + v);

            try (Statement st = c.createStatement()) {
                st.execute("DROP TABLE IF EXISTS jdbc_accounts");
                st.execute("CREATE TABLE jdbc_accounts (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, balance BIGINT NOT NULL, active BOOLEAN)");
            }

            // Batch insert through one prepared statement.
            try (PreparedStatement ps = c.prepareStatement("INSERT INTO jdbc_accounts VALUES (?, ?, ?, ?)")) {
                for (int i = 1; i <= 50; i++) {
                    ps.setLong(1, i);
                    ps.setString(2, "user-" + i);
                    ps.setLong(3, 1000L * i);
                    ps.setBoolean(4, i % 2 == 0);
                    ps.addBatch();
                }
                int[] counts = ps.executeBatch();
                check(counts.length == 50 && counts[49] == 1, "batch insert counts");
            }

            // Typed parameters + binary result transfer (int setInt → int4 OID 23).
            try (PreparedStatement ps = c.prepareStatement(
                    "SELECT id, owner, balance, active FROM jdbc_accounts WHERE id >= ? AND active = ? ORDER BY id LIMIT ?")) {
                for (int round = 0; round < 3; round++) {
                    ps.setInt(1, 40);
                    ps.setBoolean(2, true);
                    ps.setInt(3, 3);
                    try (ResultSet rs = ps.executeQuery()) {
                        check(rs.next() && rs.getLong(1) == 40 && rs.getString(2).equals("user-40")
                                && rs.getLong(3) == 40000 && rs.getBoolean(4), "first row round " + round);
                        check(rs.next() && rs.getInt("id") == 42, "second row");
                        check(rs.next() && rs.getInt("id") == 44, "third row");
                        check(!rs.next(), "limit respected");
                    }
                }
                ResultSetMetaData md = ps.getMetaData();
                check(md.getColumnType(1) == Types.BIGINT && md.getColumnType(4) == Types.BIT
                        || md.getColumnType(4) == Types.BOOLEAN, "result metadata types");
            }

            // A money transfer in an explicit transaction.
            c.setAutoCommit(false);
            try (PreparedStatement debit = c.prepareStatement(
                         "UPDATE jdbc_accounts SET balance = balance - ? WHERE id = ? AND balance >= ? RETURNING balance");
                 PreparedStatement credit = c.prepareStatement(
                         "UPDATE jdbc_accounts SET balance = balance + ? WHERE id = ?")) {
                debit.setLong(1, 700); debit.setLong(2, 1); debit.setLong(3, 700);
                try (ResultSet rs = debit.executeQuery()) {
                    check(rs.next() && rs.getLong(1) == 300, "RETURNING new balance");
                }
                credit.setLong(1, 700); credit.setLong(2, 2);
                check(credit.executeUpdate() == 1, "credit row count");
            }
            c.commit();

            // Rolled-back work disappears.
            try (Statement st = c.createStatement()) {
                st.executeUpdate("UPDATE jdbc_accounts SET balance = 0");
            }
            c.rollback();
            c.setAutoCommit(true);
            try (Statement st = c.createStatement();
                 ResultSet rs = st.executeQuery("SELECT sum(balance), count(*) FROM jdbc_accounts")) {
                check(rs.next() && rs.getLong(1) == 1275000 && rs.getLong(2) == 50, "money conserved after commit+rollback");
            }

            // Constraint violation surfaces as SQLSTATE 23505, then the connection keeps working.
            try (Statement st = c.createStatement()) {
                st.execute("INSERT INTO jdbc_accounts VALUES (1, 'dup', 0, false)");
                check(false, "duplicate key must fail");
            } catch (SQLException e) {
                check("23505".equals(e.getSQLState()), "SQLSTATE 23505, got " + e.getSQLState());
            }
            // An error inside a transaction aborts it until rollback (25P02).
            c.setAutoCommit(false);
            try (Statement st = c.createStatement()) {
                try {
                    st.executeQuery("SELECT 1 / 0");
                    check(false, "division by zero must fail");
                } catch (SQLException e) {
                    check("22012".equals(e.getSQLState()), "SQLSTATE 22012");
                }
                try {
                    st.executeQuery("SELECT 1");
                    check(false, "aborted transaction must refuse statements");
                } catch (SQLException e) {
                    check("25P02".equals(e.getSQLState()), "SQLSTATE 25P02");
                }
            }
            c.rollback();
            c.setAutoCommit(true);

            // NULL parameters and NULL results.
            try (PreparedStatement ps = c.prepareStatement("SELECT coalesce(?, 'fallback'), ?::bigint IS NULL")) {
                ps.setNull(1, Types.VARCHAR);
                ps.setNull(2, Types.BIGINT);
                try (ResultSet rs = ps.executeQuery()) {
                    check(rs.next() && rs.getString(1).equals("fallback") && rs.getBoolean(2), "NULL params");
                }
            }
            try (Statement st = c.createStatement()) {
                st.execute("DROP TABLE jdbc_accounts");
            }
        }
        System.out.println("JDBC OK: " + checks + " checks passed");
    }
}
