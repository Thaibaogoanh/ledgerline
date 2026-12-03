package dev.ledgerline.ledger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * Ledger behaviour, written once, run on loopdb and (when configured) on
 * PostgreSQL. Each test uses its own account ids, so tests can share one
 * database; the invariants are global and checked after every test.
 */
public abstract class LedgerContract {

    protected abstract String jdbcUrl();

    protected Properties jdbcProps() {
        return new Properties();
    }

    /** Whether contention must show up as retries (true for loopdb's single writer). */
    protected boolean contentionCausesRetries() {
        return true;
    }

    protected Ledger ledger;
    protected long base;  // account ids for this test: base+1, base+2, ...
    private static final AtomicLong EXEC_IDS = new AtomicLong(System.nanoTime());

    protected Ledger newLedger() {
        return new Ledger(jdbcUrl(), jdbcProps(), 10, 60);
    }

    @BeforeEach
    void open() {
        ledger = newLedger();
        ledger.migrate();
        base = ThreadLocalRandom.current().nextLong(1, 1L << 40) * 1000;
    }

    @AfterEach
    void checkAndClose() {
        try {
            assertEquals(List.of(), ledger.checkInvariants());
        } finally {
            ledger.close();
        }
    }

    protected static Execution exec(long buyer, long seller, String symbol, long price, long qty) {
        long id = EXEC_IDS.incrementAndGet();
        return new Execution(id, id, 2 * id, 2 * id + 1, buyer, seller, symbol, price, qty);
    }

    private String dep(String what) {
        return "dep:" + base + ":" + what + ":" + ThreadLocalRandom.current().nextLong();
    }

    @Test
    void trade_moves_cash_shares_and_fees_and_balances_postings() {
        long buyer = base + 1;
        long seller = base + 2;
        ledger.deposit(dep("b"), buyer, "USD", 1_000_000);
        ledger.deposit(dep("s"), seller, "ACME", 100);
        long feesBefore = ledger.balance(Posting.FEES, "USD");

        // 5 ACME at 100.00 USD: notional 50_000 cents, 10 bps fee = 50 per side.
        assertEquals(Ledger.Outcome.APPLIED, ledger.settle(exec(buyer, seller, "ACME", 10_000, 5)));

        assertEquals(1_000_000 - 50_050, ledger.balance(buyer, "USD"));
        assertEquals(49_950, ledger.balance(seller, "USD"));
        assertEquals(5, ledger.balance(buyer, "ACME"));
        assertEquals(95, ledger.balance(seller, "ACME"));
        assertEquals(feesBefore + 100, ledger.balance(Posting.FEES, "USD"));
    }

    @Test
    void the_same_execution_delivered_twice_settles_once() {
        long buyer = base + 1;
        long seller = base + 2;
        ledger.deposit(dep("b"), buyer, "USD", 1_000_000);
        ledger.deposit(dep("s"), seller, "ACME", 100);
        Execution e = exec(buyer, seller, "ACME", 10_000, 5);
        assertEquals(Ledger.Outcome.APPLIED, ledger.settle(e));
        assertEquals(Ledger.Outcome.DUPLICATE, ledger.settle(e));
        assertEquals(Ledger.Outcome.DUPLICATE, ledger.settle(e));
        assertEquals(5, ledger.balance(buyer, "ACME"));
        assertEquals(1_000_000 - 50_050, ledger.balance(buyer, "USD"));
    }

    @Test
    void deposits_are_idempotent_by_event_id() {
        long a = base + 1;
        String id = dep("once");
        assertEquals(Ledger.Outcome.APPLIED, ledger.deposit(id, a, "USD", 700));
        assertEquals(Ledger.Outcome.DUPLICATE, ledger.deposit(id, a, "USD", 700));
        assertEquals(700, ledger.balance(a, "USD"));
    }

    @Test
    void insufficient_cash_is_rejected_recorded_and_changes_nothing() {
        long buyer = base + 1;
        long seller = base + 2;
        ledger.deposit(dep("b"), buyer, "USD", 50_049);  // one cent short of 50_050
        ledger.deposit(dep("s"), seller, "ACME", 100);
        long rejectedBefore = ledger.journalCount("REJECTED");
        Execution e = exec(buyer, seller, "ACME", 10_000, 5);

        assertEquals(Ledger.Outcome.REJECTED, ledger.settle(e));
        assertEquals(Ledger.Outcome.DUPLICATE, ledger.settle(e));  // decision is final

        assertEquals(50_049, ledger.balance(buyer, "USD"));
        assertEquals(100, ledger.balance(seller, "ACME"));
        assertEquals(0, ledger.balance(buyer, "ACME"));
        assertEquals(rejectedBefore + 1, ledger.journalCount("REJECTED"));
    }

    @Test
    void exactly_enough_cash_is_accepted_and_leaves_zero() {
        long buyer = base + 1;
        long seller = base + 2;
        ledger.deposit(dep("b"), buyer, "USD", 50_050);
        ledger.deposit(dep("s"), seller, "ACME", 5);
        assertEquals(Ledger.Outcome.APPLIED, ledger.settle(exec(buyer, seller, "ACME", 10_000, 5)));
        assertEquals(0, ledger.balance(buyer, "USD"));
        assertEquals(0, ledger.balance(seller, "ACME"));
    }

    @Test
    void insufficient_shares_are_rejected() {
        long buyer = base + 1;
        long seller = base + 2;
        ledger.deposit(dep("b"), buyer, "USD", 1_000_000);
        ledger.deposit(dep("s"), seller, "ACME", 4);
        assertEquals(Ledger.Outcome.REJECTED, ledger.settle(exec(buyer, seller, "ACME", 10_000, 5)));
        assertEquals(4, ledger.balance(seller, "ACME"));
    }

    @Test
    void self_trade_only_needs_the_fees_and_nets_shares_to_zero() {
        long a = base + 1;
        ledger.deposit(dep("a"), a, "USD", 100);  // fees are 2 x 50 = 100
        ledger.deposit(dep("a2"), a, "ACME", 5);
        assertEquals(Ledger.Outcome.APPLIED, ledger.settle(exec(a, a, "ACME", 10_000, 5)));
        assertEquals(0, ledger.balance(a, "USD"));
        assertEquals(5, ledger.balance(a, "ACME"));
    }

    @Test
    void overflowing_notional_is_refused_before_touching_the_database() {
        Execution huge = exec(base + 1, base + 2, "ACME", Long.MAX_VALUE / 2, 3);
        assertThrows(ArithmeticException.class, () -> ledger.settle(huge));
    }

    @Test
    void concurrent_settlements_never_overdraw_and_conflicts_are_retried() throws Exception {
        long buyer = base + 1;
        int sellers = 16;
        // Buyer can afford exactly 40 trades of 1 ACME at 10.00 (1000 + 1 fee).
        ledger.deposit(dep("b"), buyer, "USD", 40 * 1_001);
        for (int s = 0; s < sellers; s++) {
            ledger.deposit(dep("s" + s), base + 100 + s, "ACME", 10);
        }
        int threads = 8;
        int perThread = 10;  // 80 attempts for 40 affordable trades
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        List<Future<long[]>> results = new ArrayList<>();
        for (int t = 0; t < threads; t++) {
            int id = t;
            results.add(pool.submit(() -> {
                long applied = 0;
                long rejected = 0;
                try (Ledger mine = newLedger()) {
                    for (int i = 0; i < perThread; i++) {
                        long seller = base + 100 + (id * perThread + i) % sellers;
                        switch (mine.settle(exec(buyer, seller, "ACME", 1_000, 1))) {
                            case APPLIED -> applied++;
                            case REJECTED -> rejected++;
                            case DUPLICATE -> throw new AssertionError("fresh execution seen as duplicate");
                        }
                    }
                    return new long[] {applied, rejected, mine.retries()};
                }
            }));
        }
        long applied = 0;
        long rejected = 0;
        long retries = 0;
        for (Future<long[]> f : results) {
            long[] r = f.get();
            applied += r[0];
            rejected += r[1];
            retries += r[2];
        }
        pool.shutdown();

        assertEquals(40, applied, "exactly the affordable trades go through");
        assertEquals(threads * perThread - 40, rejected);
        assertEquals(0, ledger.balance(buyer, "USD"));
        assertEquals(40, ledger.balance(buyer, "ACME"));
        if (contentionCausesRetries()) {
            assertTrue(retries > 0, "8 writers on one account must have collided at least once");
        }
        System.out.println("[" + getClass().getSimpleName() + "] concurrent: applied=" + applied
                + " rejected=" + rejected + " retries=" + retries);
    }
}
