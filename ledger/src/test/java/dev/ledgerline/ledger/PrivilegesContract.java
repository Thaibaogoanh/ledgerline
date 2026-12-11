package dev.ledgerline.ledger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.ThreadLocalRandom;
import org.junit.jupiter.api.Test;

/**
 * The settlement worker runs with least privilege ({@link Ledger#grantWorker}):
 * it settles trades, but cannot rewrite or delete history or change the
 * schema. Written once, run on loopdb (real SCRAM logins) and PostgreSQL,
 * so the GRANTs are portable SQL and both databases refuse the same things.
 */
public abstract class PrivilegesContract {

    protected static final String WORKER = "ledger_worker";

    protected abstract String jdbcUrl();

    /** An account that owns (or may create) the ledger tables. */
    protected abstract Properties ownerProps();

    /** The {@link #WORKER} account, which has no privileges of its own. */
    protected abstract Properties workerProps();

    @Test
    void the_worker_settles_trades_but_cannot_rewrite_history() throws SQLException {
        try (Ledger owner = new Ledger(jdbcUrl(), ownerProps(), 10, 30)) {
            owner.migrate();
            owner.grantWorker(WORKER);
        }

        long base = ThreadLocalRandom.current().nextLong(1, 1L << 40) * 1000;
        try (Ledger worker = new Ledger(jdbcUrl(), workerProps(), 10, 30)) {
            worker.ensureSchema();  // may not CREATE; the tables are there
            assertEquals(Ledger.Outcome.APPLIED, worker.deposit("priv:" + base + ":usd", base + 1, "USD", 1_000_000));
            assertEquals(Ledger.Outcome.APPLIED, worker.deposit("priv:" + base + ":acme", base + 2, "ACME", 10));
            Execution e = new Execution(base, 1, 2 * base, 2 * base + 1, base + 1, base + 2, "ACME", 1_000, 3);
            assertEquals(Ledger.Outcome.APPLIED, worker.settle(e));
            assertEquals(Ledger.Outcome.DUPLICATE, worker.settle(e));
            assertEquals(3, worker.balance(base + 1, "ACME"));
            assertEquals(List.of(), worker.checkInvariants());
        }

        String event = "priv:" + base + ":usd";
        List<String> forbidden = List.of(
                "UPDATE ledger_journal SET detail = 'forged' WHERE event_id = '" + event + "'",
                "DELETE FROM ledger_journal WHERE event_id = '" + event + "'",
                "UPDATE ledger_postings SET amount = 0 WHERE event_id = '" + event + "'",
                "DELETE FROM ledger_postings WHERE event_id = '" + event + "'",
                "DELETE FROM ledger_balances WHERE account = 'none'",
                "DROP TABLE ledger_postings",
                "CREATE TABLE ledger_shadow (a BIGINT)");
        try (Connection c = DriverManager.getConnection(jdbcUrl(), workerProps())) {
            for (String sql : forbidden) {
                SQLException ex = assertThrows(SQLException.class, () -> {
                    try (Statement s = c.createStatement()) {
                        s.execute(sql);
                    }
                }, sql);
                assertEquals("42501", ex.getSQLState(), sql + ": " + ex.getMessage());
            }
        }

        // Nothing the refused statements targeted changed.
        try (Ledger owner = new Ledger(jdbcUrl(), ownerProps(), 10, 30)) {
            assertEquals(1_000_000 - 3_000 - 3, owner.balance(base + 1, "USD"));
            assertEquals(List.of(), owner.checkInvariants());
        }
    }
}
