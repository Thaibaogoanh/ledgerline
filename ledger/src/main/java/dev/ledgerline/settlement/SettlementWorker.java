package dev.ledgerline.settlement;

import dev.ledgerline.ledger.LedgerException;
import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.BusRecord;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.ledger.Execution;
import dev.ledgerline.ledger.ExecutionCodec;
import dev.ledgerline.ledger.Ledger;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;

/**
 * Consumes {@code trading-executions} and settles each one in the ledger.
 *
 * <pre>
 *   loop:
 *     records = consumer.poll()                    (1) read from the bus
 *     for r in records: ledger.settle(r)           (2) one DB transaction each, COMMITTED
 *     consumer.commit(last.offset + 1)             (3) only now move the group's position
 * </pre>
 *
 * Crash between (2) and (3): the DB has the effects, the bus does not know.
 * The restarted worker gets those records again (at-least-once) and the
 * ledger answers DUPLICATE for each (idempotency key = execution id). The
 * reverse order, commit offset then write DB, would lose settlements on a
 * crash in between: at-most-once, unacceptable for money.
 *
 * <p>This is "effectively once": delivered possibly many times, applied once.
 * Kafka's transactions (exactly-once) only cover Kafka-to-Kafka; once the
 * effect lives in another database, idempotency in that database is the tool.
 */
public final class SettlementWorker implements AutoCloseable {

    /** Counts of what happened, for logs and tests. */
    public static final class Stats {
        public long applied;
        public long duplicates;
        public long rejected;
        public long poison;
        public long batches;
        /** Times the worker lost the bus or the database and started over. */
        public long recoveries;

        public long total() {
            return applied + duplicates + rejected + poison;
        }

        @Override
        public String toString() {
            return "applied=" + applied + " duplicates=" + duplicates + " rejected=" + rejected
                    + " poison=" + poison + " batches=" + batches + " recoveries=" + recoveries;
        }
    }

    /** Test hook: runs after the DB work of a batch, before the offset commit. */
    @FunctionalInterface
    public interface BeforeOffsetCommit {
        void run(List<BusRecord> batch);
    }

    private final EventBus bus;
    private final String group;
    private final String topic;
    private BusConsumer consumer;  // null while recovering from a failure
    private final Ledger ledger;
    private final int batchSize;
    private final Stats stats = new Stats();
    private BeforeOffsetCommit hook = batch -> {};
    private volatile boolean running = true;
    private boolean transactionPerBatch = true;

    public SettlementWorker(EventBus bus, Ledger ledger, String group, String topic, int batchSize) {
        this.bus = bus;
        this.group = group;
        this.topic = topic;
        // Subscribed lazily (first runOnce / position): a worker process can
        // start while the broker is down and simply wait for it.
        this.ledger = ledger;
        this.batchSize = batchSize;
    }

    /**
     * true (default): the whole poll batch is one DB transaction, so one
     * fsync covers up to batchSize settlements. false: one transaction per
     * record: lower latency per record, far lower throughput. Both give the
     * same balances; the batch is the unit of redelivery either way.
     */
    public SettlementWorker transactionPerBatch(boolean enabled) {
        this.transactionPerBatch = enabled;
        return this;
    }

    public SettlementWorker beforeOffsetCommit(BeforeOffsetCommit hook) {
        this.hook = hook;
        return this;
    }

    /** Processes at most one batch. Returns how many records it handled. */
    public int runOnce(Duration pollTimeout) {
        if (consumer == null) {
            consumer = bus.subscribe(group, topic);  // resumes at the committed offset
        }
        List<BusRecord> batch = consumer.poll(pollTimeout, batchSize);
        if (batch.isEmpty()) {
            return 0;
        }
        // Decode and validate every record first. A record that can never be
        // applied (undecodable, or price x qty overflows a long) becomes a
        // POISON entry keyed by its log position: recorded once, visible to
        // operators, and it does not block the records behind it.
        List<Ledger.Command> cmds = new ArrayList<>(batch.size());
        for (BusRecord r : batch) {
            try {
                Execution e = ExecutionCodec.decode(r.value());
                cmds.add(Ledger.Command.trade(e, ledger.feeBps()));
            } catch (IllegalArgumentException | ArithmeticException bad) {
                String id = "poison:" + r.topic() + "/" + r.partition() + "/" + r.offset();
                cmds.add(Ledger.Command.poison(id, String.valueOf(bad.getMessage())));
            }
        }
        List<Ledger.Outcome> outcomes;
        if (transactionPerBatch) {
            outcomes = ledger.applyAll(cmds);  // one transaction, one fsync
        } else {
            outcomes = new ArrayList<>(cmds.size());
            for (Ledger.Command c : cmds) {
                outcomes.add(ledger.apply(c));  // one transaction (and fsync) each
            }
        }
        for (int i = 0; i < cmds.size(); i++) {
            boolean poison = cmds.get(i).kind().equals("POISON");
            switch (outcomes.get(i)) {
                case APPLIED -> {
                    if (poison) {
                        stats.poison++;
                    } else {
                        stats.applied++;
                    }
                }
                case DUPLICATE -> stats.duplicates++;
                case REJECTED -> stats.rejected++;
            }
        }
        hook.run(batch);
        consumer.commit(batch.get(batch.size() - 1).offset() + 1);
        stats.batches++;
        return batch.size();
    }

    /** Runs until {@link #stop()} or until the topic stays empty for {@code idleExit}. */
    public void runUntilIdle(Duration pollTimeout, Duration idleExit) {
        long idleSince = System.nanoTime();
        while (running) {
            if (runOnce(pollTimeout) > 0) {
                idleSince = System.nanoTime();
            } else if (System.nanoTime() - idleSince > idleExit.toNanos()) {
                return;
            }
        }
    }

    /** Runs until {@link #stop()}. */
    public void run(Duration pollTimeout) {
        while (running) {
            runOnce(pollTimeout);
        }
    }

    /**
     * Runs until {@link #stop()} and survives the bus or the database going
     * away (broker restart, DB restart, network cut). On a failure it drops
     * the consumer and subscribes again, which restarts from the group's
     * COMMITTED offset: whatever the failed batch did or did not commit in the
     * database, its records come again and the idempotency gate sorts out
     * which ones were already applied. Backoff 100 ms doubling to 2 s.
     *
     * <p>The interesting case is the ambiguous commit: the DB connection dies
     * after COMMIT was sent but before the answer arrived. The worker cannot
     * know whether the batch is in the ledger. It does not need to: replaying
     * it is safe either way.
     */
    public void runResilient(Duration pollTimeout) {
        long backoffMs = 100;
        while (running) {
            try {
                runOnce(pollTimeout);
                backoffMs = 100;
            } catch (BusException | LedgerException e) {
                stats.recoveries++;
                System.err.println("settlement: " + e.getClass().getSimpleName() + ": " + e.getMessage()
                        + " -> resubscribing in " + backoffMs + " ms");
                dropConsumer();
                sleep(backoffMs);
                backoffMs = Math.min(backoffMs * 2, 2_000);
            }
        }
    }

    private void dropConsumer() {
        if (consumer != null) {
            try {
                consumer.close();
            } catch (RuntimeException ignored) {
                // the connection is already broken; nothing to release cleanly
            }
            consumer = null;
        }
    }

    private static void sleep(long ms) {
        try {
            Thread.sleep(ms);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    public void stop() {
        running = false;
    }

    public Stats stats() {
        return stats;
    }

    public long position() {
        if (consumer == null) {
            consumer = bus.subscribe(group, topic);
        }
        return consumer.position();
    }

    @Override
    public void close() {
        dropConsumer();
    }
}
