package dev.ledgerline.settlement;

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

        public long total() {
            return applied + duplicates + rejected + poison;
        }

        @Override
        public String toString() {
            return "applied=" + applied + " duplicates=" + duplicates + " rejected=" + rejected
                    + " poison=" + poison + " batches=" + batches;
        }
    }

    /** Test hook: runs after the DB work of a batch, before the offset commit. */
    @FunctionalInterface
    public interface BeforeOffsetCommit {
        void run(List<BusRecord> batch);
    }

    private final BusConsumer consumer;
    private final Ledger ledger;
    private final int batchSize;
    private final Stats stats = new Stats();
    private BeforeOffsetCommit hook = batch -> {};
    private volatile boolean running = true;
    private boolean transactionPerBatch = true;

    public SettlementWorker(EventBus bus, Ledger ledger, String group, String topic, int batchSize) {
        this.consumer = bus.subscribe(group, topic);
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

    public void stop() {
        running = false;
    }

    public Stats stats() {
        return stats;
    }

    public long position() {
        return consumer.position();
    }

    @Override
    public void close() {
        consumer.close();
    }
}
