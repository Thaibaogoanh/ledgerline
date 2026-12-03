package dev.ledgerline.settlement;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.bus.EventBus;
import dev.ledgerline.ledger.Execution;
import dev.ledgerline.ledger.ExecutionCodec;
import dev.ledgerline.ledger.Ledger;
import dev.ledgerline.ledger.Posting;
import dev.ledgerline.testsupport.ServerProcess;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * End to end: executions on the bus -> SettlementWorker -> ledger in loopdb.
 * Written once, run once per bus adapter. The expected balances come from an
 * in-memory model that applies the same rules in log order.
 */
public abstract class SettlementPipelineContract {

    protected abstract EventBus connect();

    @TempDir
    static Path dbDir;

    static ServerProcess db;

    @BeforeAll
    static void startDb() {
        db = ServerProcess.loopdb(dbDir);
    }

    @AfterAll
    static void stopDb() {
        if (db != null) {
            db.close();
        }
    }

    private static final int FEE_BPS = 10;
    private static final Duration POLL = Duration.ofMillis(200);
    private static final Duration IDLE = Duration.ofSeconds(2);

    private Ledger ledger;
    private EventBus bus;
    private long base;
    private String topic;
    private final Map<String, Long> model = new HashMap<>();

    @BeforeEach
    void open() {
        ledger = new Ledger(db.jdbcUrl(), new java.util.Properties(), FEE_BPS, 60);
        ledger.migrate();
        bus = connect();
        base = ThreadLocalRandom.current().nextLong(1, 1L << 40) * 1000;
        topic = "exec-" + base;
        model.clear();
    }

    @AfterEach
    void close() {
        try {
            assertEquals(List.of(), ledger.checkInvariants());
        } finally {
            bus.close();
            ledger.close();
        }
    }

    // ------------------------------------------------------------- model

    private void fund(int accounts) {
        for (int a = 1; a <= accounts; a++) {
            ledger.deposit("dep:" + base + ":usd:" + a, base + a, "USD", 200_000);
            ledger.deposit("dep:" + base + ":acme:" + a, base + a, "ACME", 30);
            model.merge(Posting.account(base + a) + "/USD", 200_000L, Long::sum);
            model.merge(Posting.account(base + a) + "/ACME", 30L, Long::sum);
        }
    }

    /** Same rule as Ledger.apply: all legs or nothing, customers never negative. */
    private void modelApply(Execution e) {
        Map<String, Long> net = new HashMap<>();
        for (Posting p : Posting.forTrade(e, FEE_BPS)) {
            net.merge(p.account() + "/" + p.asset(), p.amount(), Long::sum);
        }
        for (Map.Entry<String, Long> n : net.entrySet()) {
            if (n.getKey().startsWith("acct:") && model.getOrDefault(n.getKey(), 0L) + n.getValue() < 0) {
                return;  // rejected
            }
        }
        net.forEach((k, v) -> model.merge(k, v, Long::sum));
    }

    private void assertMatchesModel(int accounts) {
        for (int a = 1; a <= accounts; a++) {
            for (String asset : List.of("USD", "ACME")) {
                String k = Posting.account(base + a) + "/" + asset;
                assertEquals(model.getOrDefault(k, 0L).longValue(), ledger.balance(base + a, asset), k);
            }
        }
    }

    /** Publishes n random trades (and returns them in log order). */
    private List<Execution> publishTrades(int n, int accounts, long seed) {
        Random rnd = new Random(seed);
        List<Execution> out = new ArrayList<>();
        for (int i = 0; i < n; i++) {
            long id = base + 10_000 + i;
            Execution e = new Execution(id, i, 2 * id, 2 * id + 1,
                    base + 1 + rnd.nextInt(accounts), base + 1 + rnd.nextInt(accounts),
                    "ACME", 900 + rnd.nextInt(300), 1 + rnd.nextInt(8));
            bus.publish(topic, Long.toString(id), ExecutionCodec.encode(e));
            out.add(e);
        }
        return out;
    }

    // ------------------------------------------------------------- tests

    @Test
    void trades_duplicates_and_poison_settle_exactly_as_the_model_says() {
        int accounts = 8;
        fund(accounts);
        List<Execution> trades = publishTrades(150, accounts, 42);
        // The matching engine retried 10 publishes: same execution ids again.
        for (int i = 0; i < 10; i++) {
            Execution again = trades.get(i * 7);
            bus.publish(topic, "dup", ExecutionCodec.encode(again));
        }
        // Two records no settlement can ever accept.
        bus.publish(topic, "junk", "{not json".getBytes(StandardCharsets.UTF_8));
        bus.publish(topic, "huge", ExecutionCodec.encode(new Execution(base + 99_999, 0, 0, 0,
                base + 1, base + 2, "ACME", Long.MAX_VALUE / 2, 3)));

        trades.forEach(this::modelApply);

        try (SettlementWorker w = new SettlementWorker(bus, ledger, "ledger", topic, 25)) {
            w.runUntilIdle(POLL, IDLE);
            SettlementWorker.Stats s = w.stats();
            assertEquals(150, s.applied + s.rejected, s.toString());
            assertEquals(10, s.duplicates, s.toString());
            assertEquals(2, s.poison, s.toString());
            assertTrue(s.rejected > 0 && s.applied > 0, "the run exercised both paths: " + s);
            assertEquals(162, w.position());
        }
        assertMatchesModel(accounts);

        // A restarted worker of the same group finds nothing left to do.
        try (SettlementWorker w = new SettlementWorker(bus, ledger, "ledger", topic, 25)) {
            assertEquals(162, w.position());
            assertEquals(0, w.runOnce(POLL));
        }
    }

    @Test
    void crash_after_db_commit_before_offset_commit_redelivers_but_applies_once() {
        int accounts = 6;
        fund(accounts);
        List<Execution> trades = publishTrades(100, accounts, 7);
        trades.forEach(this::modelApply);

        AtomicInteger batches = new AtomicInteger();
        try (SettlementWorker crashing = new SettlementWorker(bus, ledger, "ledger", topic, 20)) {
            crashing.beforeOffsetCommit(batch -> {
                if (batches.incrementAndGet() == 3) {
                    // Batch 3 is in the database; the process "dies" before
                    // telling the bus. Offsets 40..59 stay uncommitted.
                    throw new IllegalStateException("simulated crash");
                }
            });
            assertThrows(IllegalStateException.class, () -> crashing.runUntilIdle(POLL, IDLE));
        }

        try (EventBus fresh = connect();
             SettlementWorker w = new SettlementWorker(fresh, ledger, "ledger", topic, 20)) {
            assertEquals(40, w.position(), "restart resumes at the last committed offset");
            w.runUntilIdle(POLL, IDLE);
            assertEquals(20, w.stats().duplicates, "batch 3 came again and was recognised: " + w.stats());
            assertEquals(40, w.stats().applied + w.stats().rejected, "offsets 60..99 were new");
            assertEquals(100, w.position());
        }
        assertMatchesModel(accounts);
    }

    @Test
    void one_transaction_per_record_gives_the_same_balances_as_one_per_batch() {
        int accounts = 5;
        fund(accounts);
        List<Execution> trades = publishTrades(60, accounts, 11);
        trades.forEach(this::modelApply);
        try (SettlementWorker w = new SettlementWorker(bus, ledger, "ledger", topic, 16)) {
            w.transactionPerBatch(false);
            w.runUntilIdle(POLL, IDLE);
            assertEquals(60, w.stats().applied + w.stats().rejected, w.stats().toString());
        }
        assertMatchesModel(accounts);
    }

    @Test
    void two_groups_consume_the_same_topic_independently() {
        int accounts = 4;
        fund(accounts);
        publishTrades(30, accounts, 3);
        try (SettlementWorker ledgerGroup = new SettlementWorker(bus, ledger, "ledger", topic, 50)) {
            ledgerGroup.runUntilIdle(POLL, IDLE);
            assertEquals(30, ledgerGroup.position());
        }
        // A second group (say, an audit replayer) sees every record again, and
        // the ledger's idempotency turns all 30 into no-ops.
        try (SettlementWorker audit = new SettlementWorker(bus, ledger, "audit", topic, 50)) {
            audit.runUntilIdle(POLL, IDLE);
            assertEquals(30, audit.stats().duplicates);
        }
    }
}
