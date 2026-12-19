package dev.ledgerline;

import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.ledger.Execution;
import dev.ledgerline.ledger.ExecutionCodec;
import java.util.function.Supplier;

/**
 * At-least-once publishing of a fixed list of executions: each record is
 * sent again, on a new connection, until the broker acknowledges it, and
 * the next one waits for that. A send that failed after the broker had
 * written it leaves a duplicate in the log; the ledger's idempotency key
 * (the execution id) absorbs it. The first copy of every record is
 * therefore in the list's order.
 *
 * <p>Gives up (BusException) when one record has failed for longer than
 * {@code giveUpNanos} without a single success in between: a broker that
 * is gone for good is the operator's problem, not a reason to spin.
 */
final class Publisher {
    /** Time source and sleep, replaceable in tests. */
    interface Clock {
        long nanoTime();

        void sleepNanos(long nanos) throws InterruptedException;
    }

    static final Clock SYSTEM = new Clock() {
        @Override
        public long nanoTime() {
            return System.nanoTime();
        }

        @Override
        public void sleepNanos(long nanos) throws InterruptedException {
            if (nanos > 0) {
                Thread.sleep(nanos / 1_000_000, (int) (nanos % 1_000_000));
            }
        }
    };

    record Result(int published, long retries) {}

    private Publisher() {}

    /**
     * @param ratePerSecond 0 for as fast as the broker acknowledges
     */
    static Result publishAll(Supplier<EventBus> connect, String topic, Execution[] all,
            int ratePerSecond, long giveUpNanos, Clock clock) throws InterruptedException {
        if (ratePerSecond < 0) {
            throw new IllegalArgumentException("--rate must be >= 0");
        }
        EventBus bus = null;
        long retries = 0;
        long backoff = 50_000_000L; // 50 ms, doubled up to 1 s
        long t0 = clock.nanoTime();
        try {
            for (int i = 0; i < all.length; i++) {
                if (ratePerSecond > 0) {
                    // Paced from the start, not from the last send: a pause
                    // for a dead broker is caught up afterwards.
                    clock.sleepNanos(t0 + i * 1_000_000_000L / ratePerSecond - clock.nanoTime());
                }
                Execution e = all[i];
                byte[] value = ExecutionCodec.encode(e);
                long failingSince = -1;
                while (true) {
                    try {
                        if (bus == null) {
                            bus = connect.get();
                        }
                        bus.publish(topic, Long.toString(e.executionId()), value);
                        backoff = 50_000_000L;
                        break;
                    } catch (BusException ex) {
                        long now = clock.nanoTime();
                        if (failingSince < 0) {
                            failingSince = now;
                        } else if (now - failingSince > giveUpNanos) {
                            throw new BusException("execution " + e.executionId() + " unacknowledged for "
                                    + (now - failingSince) / 1_000_000 + " ms, giving up", ex);
                        }
                        retries++;
                        closeQuietly(bus);
                        bus = null;
                        clock.sleepNanos(backoff);
                        backoff = Math.min(backoff * 2, 1_000_000_000L);
                    }
                }
            }
        } finally {
            closeQuietly(bus);
        }
        return new Result(all.length, retries);
    }

    private static void closeQuietly(EventBus bus) {
        if (bus != null) {
            try {
                bus.close();
            } catch (RuntimeException ignored) {
                // a broken connection may fail to close; it is dropped anyway
            }
        }
    }
}
