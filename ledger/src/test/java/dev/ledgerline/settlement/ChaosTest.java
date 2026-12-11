package dev.ledgerline.settlement;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.loopmq.LoopMqEventBus;
import dev.ledgerline.ledger.Execution;
import dev.ledgerline.ledger.ExecutionCodec;
import dev.ledgerline.ledger.Ledger;
import dev.ledgerline.ledger.Posting;
import dev.ledgerline.testsupport.ServerProcess;
import java.nio.file.Path;
import java.time.Duration;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * Phase 5 proof: the whole self-written stack under repeated hard kills.
 *
 * <pre>
 *   producer thread ── publish (retry until ACK) ──► loopmq-broker   ◄── kill -9 at random
 *                                                         │
 *   worker PROCESS  ── poll / applyAll / commit ◄─────────┘          ◄── kill -9 at random
 *   (Main settle)         │
 *                         ▼
 *                    loopdb-server                                     ◄── kill -9 at random
 * </pre>
 *
 * While trades flow, a chaos thread kills one of the three processes with
 * SIGKILL / TerminateProcess every 0.2-1.2 s, keeps it down 0-300 ms, starts
 * it again on the same data. Nothing is shut down cleanly.
 *
 * <p>Killing the WORKER matters most: only a worker that dies between its
 * two commits (DB, then offset) can lose or double-apply a batch. Killing
 * only the servers never exercises that window, because the worker survives
 * and retries; a first version of this test did exactly that and let the
 * "commit the offset first" mutation pass. At the end:
 * <ul>
 *   <li>every generated trade has exactly one journal entry (TRADE or
 *       REJECTED): none lost, none applied twice;</li>
 *   <li>every balance equals a model that applies the trades once, in order;</li>
 *   <li>the ledger invariants hold (sum per asset 0, balances = postings,
 *       no negative customer balance, no orphan posting).</li>
 * </ul>
 * Duration: LEDGERLINE_CHAOS_SECONDS (default 20). Kill schedule:
 * LEDGERLINE_CHAOS_SEED (default 11); the same seed gives the same sequence of
 * victims and pauses, so a failing schedule can be replayed.
 */
class ChaosTest {

    private static final int FEE_BPS = 10;
    private static final int ACCOUNTS = 12;

    @TempDir
    Path dir;

    @Test
    void ledger_stays_exact_while_database_broker_and_worker_are_killed_repeatedly() throws Exception {
        int seconds = Integer.parseInt(System.getenv().getOrDefault("LEDGERLINE_CHAOS_SECONDS", "20"));
        long seed = Long.parseLong(System.getenv().getOrDefault("LEDGERLINE_CHAOS_SEED", "11"));
        long base = System.nanoTime() % 1_000_000 * 1000 + 1_000_000_000L;
        String topic = "chaos-" + base;

        // Logins as in production: the worker is not the tables' owner and
        // holds only Ledger.grantWorker's privileges, through every restart.
        try (ServerProcess db = ServerProcess.loopdb(dir, Map.of("ledger_owner", true, "ledger_worker", false));
             ServerProcess mq = ServerProcess.loopmq(dir)) {

            // ---- funding (before the chaos starts) -------------------------
            Map<String, Long> model = new HashMap<>();
            try (Ledger setup = new Ledger(db.jdbcUrl(), db.login("ledger_owner"), FEE_BPS, 60)) {
                setup.migrate();
                setup.grantWorker("ledger_worker");
                for (int a = 1; a <= ACCOUNTS; a++) {
                    setup.deposit("dep:usd:" + a, base + a, "USD", 600_000);
                    setup.deposit("dep:acme:" + a, base + a, "ACME", 120);
                    model.merge(Posting.account(base + a) + "/USD", 600_000L, Long::sum);
                    model.merge(Posting.account(base + a) + "/ACME", 120L, Long::sum);
                }
            }

            AtomicBoolean producing = new AtomicBoolean(true);
            AtomicBoolean chaos = new AtomicBoolean(true);
            List<Throwable> failures = new CopyOnWriteArrayList<>();
            List<Execution> trades = new CopyOnWriteArrayList<>();
            AtomicLong publishRetries = new AtomicLong();
            AtomicInteger dbKills = new AtomicInteger();
            AtomicInteger mqKills = new AtomicInteger();
            AtomicInteger workerKills = new AtomicInteger();

            // ---- settlement worker: its own JVM, the production entry point -
            ServerProcess worker = ServerProcess.java("ledger-worker", "settling", db.loginEnv("ledger_worker"),
                    "dev.ledgerline.Main",
                    "settle", "--bus", "loopmq://127.0.0.1:" + mq.port(), "--db", db.jdbcUrl(),
                    "--topic", topic, "--group", "ledger", "--batch", "50");

            // ---- producer: the matching engine's role ----------------------
            Thread producer = new Thread(() -> {
                Random rnd = new Random(7);
                EventBus bus = null;
                try {
                    long deadline = System.nanoTime() + Duration.ofSeconds(seconds).toNanos();
                    for (int i = 0; System.nanoTime() < deadline; i++) {
                        long id = base + 10_000 + i;
                        Execution e = new Execution(id, i, 2 * id, 2 * id + 1,
                                base + 1 + rnd.nextInt(ACCOUNTS), base + 1 + rnd.nextInt(ACCOUNTS),
                                "ACME", 900 + rnd.nextInt(300), 1 + rnd.nextInt(6));
                        byte[] value = ExecutionCodec.encode(e);
                        // At-least-once publishing: retry the SAME record until
                        // the broker ACKs it. A publish that died after the
                        // broker wrote it becomes a duplicate in the log; the
                        // ledger's idempotency gate absorbs it.
                        while (true) {
                            try {
                                if (bus == null) {
                                    bus = new LoopMqEventBus("127.0.0.1", mq.port());
                                }
                                bus.publish(topic, Long.toString(id), value);
                                break;
                            } catch (BusException ex) {
                                publishRetries.incrementAndGet();
                                closeQuietly(bus);
                                bus = null;
                                Thread.sleep(50);
                            }
                        }
                        trades.add(e);
                        Thread.sleep(2);
                    }
                } catch (Throwable t) {
                    failures.add(t);
                } finally {
                    closeQuietly(bus);
                    producing.set(false);
                }
            }, "chaos-producer");

            // ---- chaos monkey ---------------------------------------------
            Thread monkey = new Thread(() -> {
                Random rnd = new Random(seed);
                try {
                    while (chaos.get()) {
                        Thread.sleep(200 + rnd.nextInt(1000));
                        if (!chaos.get()) {
                            break;
                        }
                        Duration down = Duration.ofMillis(rnd.nextInt(300));
                        switch (rnd.nextInt(3)) {
                            case 0 -> {
                                db.restart(down);
                                dbKills.incrementAndGet();
                            }
                            case 1 -> {
                                mq.restart(down);
                                mqKills.incrementAndGet();
                            }
                            default -> {
                                worker.restart(down);
                                workerKills.incrementAndGet();
                            }
                        }
                    }
                } catch (Throwable t) {
                    failures.add(t);
                }
            }, "chaos-monkey");

            producer.start();
            monkey.start();

            producer.join();
            chaos.set(false);
            monkey.join();

            // ---- let the worker drain everything ---------------------------
            int expected = trades.size();
            try (worker; Ledger check = new Ledger(db.jdbcUrl(), db.login("ledger_owner"), FEE_BPS, 60)) {
                long done = 0;
                long lastProgress = System.nanoTime();
                while (System.nanoTime() - lastProgress < Duration.ofSeconds(30).toNanos()) {
                    long now = check.journalCount("TRADE") + check.journalCount("REJECTED");
                    if (now != done) {
                        done = now;
                        lastProgress = System.nanoTime();
                    }
                    if (done >= expected) {
                        break;
                    }
                    Thread.sleep(200);
                }
                List<String> stats = worker.outputLines("stats ");
                System.out.printf(
                        "chaos %ds seed %d: %d trades, kill -9: loopdb %d x, loopmq %d x, worker %d x; "
                                + "publish retries %d; last worker stats: %s%n",
                        seconds, seed, expected, dbKills.get(), mqKills.get(), workerKills.get(),
                        publishRetries.get(), stats.isEmpty() ? "-" : stats.get(stats.size() - 1));

                assertEquals(List.of(), failures, "no thread died");
                assertEquals(expected, done, "every trade has exactly one journal entry");
                assertTrue(dbKills.get() > 0 && mqKills.get() > 0 && workerKills.get() > 0,
                        "all three processes were killed");

                // Same rules, applied once each, in generation order.
                for (Execution e : trades) {
                    applyToModel(model, e);
                }
                for (int a = 1; a <= ACCOUNTS; a++) {
                    for (String asset : List.of("USD", "ACME")) {
                        String k = Posting.account(base + a) + "/" + asset;
                        assertEquals(model.getOrDefault(k, 0L).longValue(), check.balance(base + a, asset), k);
                    }
                }
                assertEquals(List.of(), check.checkInvariants());
            }
        }
    }

    /** Ledger.apply's rule: all legs or nothing, customers never negative. */
    private static void applyToModel(Map<String, Long> model, Execution e) {
        Map<String, Long> net = new HashMap<>();
        for (Posting p : Posting.forTrade(e, FEE_BPS)) {
            net.merge(p.account() + "/" + p.asset(), p.amount(), Long::sum);
        }
        for (Map.Entry<String, Long> n : net.entrySet()) {
            if (n.getKey().startsWith("acct:") && model.getOrDefault(n.getKey(), 0L) + n.getValue() < 0) {
                return;
            }
        }
        net.forEach((k, v) -> model.merge(k, v, Long::sum));
    }

    private static void closeQuietly(AutoCloseable c) {
        if (c != null) {
            try {
                c.close();
            } catch (Exception ignored) {
                // already broken
            }
        }
    }
}
