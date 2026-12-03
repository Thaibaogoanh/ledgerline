package dev.ledgerline.ledger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.testsupport.ServerProcess;
import java.nio.file.Path;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** The ledger contract on our own database, plus a kill -9 test. */
class LoopDbLedgerTest extends LedgerContract {

    @TempDir
    static Path dir;

    static ServerProcess db;

    @BeforeAll
    static void start() {
        db = ServerProcess.loopdb(dir);
    }

    @AfterAll
    static void stop() {
        if (db != null) {
            db.close();
        }
    }

    @Override
    protected String jdbcUrl() {
        return db.jdbcUrl();
    }

    @Test
    void kill_9_database_mid_stream_loses_no_acknowledged_entry_and_applies_none_twice() throws Exception {
        int n = 300;
        long account = base + 1;
        AtomicInteger acknowledged = new AtomicInteger();
        AtomicReference<Throwable> failure = new AtomicReference<>();
        Thread writer = new Thread(() -> {
            try (Ledger l = newLedger()) {
                for (int i = 0; i < n; i++) {
                    // Each deposit is one autocommitted transaction. APPLIED or
                    // DUPLICATE both mean "it is in the ledger now".
                    Ledger.Outcome o = l.deposit("crash:" + base + ":" + i, account, "USD", 1);
                    assertTrue(o == Ledger.Outcome.APPLIED || o == Ledger.Outcome.DUPLICATE);
                    acknowledged.incrementAndGet();
                }
            } catch (Throwable t) {
                failure.set(t);
            }
        });
        writer.start();
        while (acknowledged.get() < n / 3 && writer.isAlive()) {
            Thread.sleep(1);
        }
        int before = acknowledged.get();
        db.restart();  // TerminateProcess / SIGKILL, then start on the same file
        writer.join(120_000);
        if (failure.get() != null) {
            throw new AssertionError("writer failed after restart; server output:\n" + db.output(), failure.get());
        }
        assertEquals(n, acknowledged.get());
        assertTrue(before > 0 && before < n, "the kill happened mid-stream (at " + before + ")");

        // Reconnect from scratch: every one of the n deposits is there exactly once.
        ledger.close();
        ledger = newLedger();
        assertEquals(n, ledger.balance(account, "USD"));
        assertEquals(List.of(), ledger.checkInvariants());
    }
}
