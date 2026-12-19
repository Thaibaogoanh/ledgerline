package dev.ledgerline;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.ledger.Execution;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

class PublisherTest {

    /** A fake clock: sleeping only moves time forward. */
    static final class FakeClock implements Publisher.Clock {
        long now;
        final List<Long> sleeps = new ArrayList<>();

        @Override
        public long nanoTime() {
            return now;
        }

        @Override
        public void sleepNanos(long nanos) {
            sleeps.add(nanos);
            if (nanos > 0) {
                now += nanos;
            }
        }
    }

    /** The broker's log, shared by every connection. */
    static final List<String> log = new ArrayList<>();

    /**
     * A connection whose sends fail on the calls listed in {@code failOn}
     * (1-based, counted over all connections); {@code afterWrite} ones fail
     * after the broker stored the record, like a broker killed before its ACK.
     */
    static final class FlakyBus implements EventBus {
        static final AtomicInteger calls = new AtomicInteger();
        static List<Integer> failOn = List.of();
        static List<Integer> afterWrite = List.of();
        boolean closed;

        @Override
        public long publish(String topic, String key, byte[] value) {
            if (closed) {
                throw new AssertionError("send on a closed connection");
            }
            int n = calls.incrementAndGet();
            if (afterWrite.contains(n)) {
                log.add(key);
                throw new BusException("connection reset after write");
            }
            if (failOn.contains(n)) {
                throw new BusException("connection reset");
            }
            log.add(key);
            return log.size() - 1;
        }

        @Override
        public BusConsumer subscribe(String group, String topic) {
            throw new UnsupportedOperationException();
        }

        @Override
        public String name() {
            return "flaky";
        }

        @Override
        public void close() {
            closed = true;
        }
    }

    private static Execution[] five() {
        return Executions.fromSeed(7, 5, 3);
    }

    private static void reset(List<Integer> failOn, List<Integer> afterWrite) {
        log.clear();
        FlakyBus.calls.set(0);
        FlakyBus.failOn = failOn;
        FlakyBus.afterWrite = afterWrite;
    }

    @Test
    void everyRecordIsAcknowledgedOnceInOrderWhenNothingFails() throws Exception {
        reset(List.of(), List.of());
        AtomicInteger connects = new AtomicInteger();
        Publisher.Result r = Publisher.publishAll(() -> {
            connects.incrementAndGet();
            return new FlakyBus();
        }, "t", five(), 0, 1_000_000_000L, new FakeClock());
        assertEquals(5, r.published());
        assertEquals(0, r.retries());
        assertEquals(1, connects.get());
        List<String> want = new ArrayList<>();
        for (Execution e : five()) {
            want.add(Long.toString(e.executionId()));
        }
        assertEquals(want, log);
    }

    @Test
    void aFailedSendIsRetriedOnANewConnectionAndDuplicatesKeepFirstCopiesInOrder() throws Exception {
        // Call 2 fails before the write, call 4 after it (a duplicate).
        reset(List.of(2), List.of(4));
        AtomicInteger connects = new AtomicInteger();
        FakeClock clock = new FakeClock();
        Publisher.Result r = Publisher.publishAll(() -> {
            connects.incrementAndGet();
            return new FlakyBus();
        }, "t", five(), 0, 10_000_000_000L, clock);
        assertEquals(2, r.retries());
        assertEquals(List.of(50_000_000L, 50_000_000L), clock.sleeps, "a success resets the backoff");
        assertEquals(3, connects.get(), "a new connection after each failure");
        assertEquals(6, log.size(), "five records and one duplicate");
        List<String> want = new ArrayList<>();
        for (Execution e : five()) {
            want.add(Long.toString(e.executionId()));
        }
        assertEquals(want, new ArrayList<>(new LinkedHashSet<>(log)), "first copies in the list's order");
    }

    @Test
    void aBrokerThatCannotBeReachedIsRetriedThenGivenUp() {
        reset(List.of(), List.of());
        FakeClock clock = new FakeClock();
        AtomicInteger connects = new AtomicInteger();
        BusException e = assertThrows(BusException.class, () -> Publisher.publishAll(() -> {
            connects.incrementAndGet();
            throw new BusException("cannot connect");
        }, "t", five(), 0, 3_000_000_000L, clock));
        assertTrue(e.getMessage().contains("giving up"), e.getMessage());
        // 50, 100, 200, 400, 800 ms, then 1 s each: past 3 s after 6 waits.
        assertEquals(List.of(50_000_000L, 100_000_000L, 200_000_000L, 400_000_000L, 800_000_000L,
                1_000_000_000L, 1_000_000_000L), clock.sleeps);
        assertEquals(8, connects.get());
        assertTrue(log.isEmpty());
    }

    @Test
    void theRateSpacesSendsFromTheStartAndCatchesUpAfterAPause() throws Exception {
        reset(List.of(3), List.of());
        FakeClock clock = new FakeClock();
        Publisher.publishAll(FlakyBus::new, "t", five(), 10, 10_000_000_000L, clock);
        // Record i is due at i * 100 ms. The failure on call 3 (record 2)
        // costs 50 ms of backoff, so record 3 waits 50 ms, not 100.
        assertEquals(List.of(0L, 100_000_000L, 100_000_000L, 50_000_000L, 50_000_000L, 100_000_000L), clock.sleeps);
    }

    @Test
    void aNegativeRateIsRefused() {
        assertThrows(IllegalArgumentException.class,
                () -> Publisher.publishAll(FlakyBus::new, "t", five(), -1, 1, new FakeClock()));
    }
}
