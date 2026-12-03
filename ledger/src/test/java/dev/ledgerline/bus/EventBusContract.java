package dev.ledgerline.bus;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import java.util.TreeSet;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import org.junit.jupiter.api.Test;

/**
 * The EventBus contract, written once, run against every adapter
 * (InMemory, LoopMq, Kafka/Redpanda). If an adapter passes this, the
 * settlement worker cannot tell the brokers apart.
 */
public abstract class EventBusContract {

    /** A NEW connection to the same backend (same topics, same offsets). */
    protected abstract EventBus connect();

    private static final Duration WAIT = Duration.ofSeconds(10);

    protected static String freshTopic() {
        return "t-" + UUID.randomUUID().toString().substring(0, 8);
    }

    private static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.UTF_8);
    }

    /** Polls until {@code n} records arrived or WAIT elapsed. */
    protected static List<BusRecord> drain(BusConsumer c, int n) {
        List<BusRecord> got = new ArrayList<>();
        long deadline = System.nanoTime() + WAIT.toNanos();
        while (got.size() < n && System.nanoTime() < deadline) {
            got.addAll(c.poll(Duration.ofMillis(200), n - got.size()));
        }
        return got;
    }

    @Test
    void publish_returns_consecutive_offsets_from_zero() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 5; i++) {
                assertEquals(i, bus.publish(topic, "k", bytes("v" + i)));
            }
        }
    }

    @Test
    void records_arrive_in_order_with_key_and_binary_safe_value() {
        String topic = freshTopic();
        byte[] allBytes = new byte[256];
        for (int i = 0; i < 256; i++) {
            allBytes[i] = (byte) i;  // includes 0x00 and invalid UTF-8
        }
        try (EventBus bus = connect()) {
            bus.publish(topic, "khóa-1", allBytes);
            bus.publish(topic, "", new byte[0]);
            bus.publish(topic, "k3", bytes("third"));
            try (BusConsumer c = bus.subscribe("g", topic)) {
                List<BusRecord> got = drain(c, 3);
                assertEquals(3, got.size());
                assertEquals("khóa-1", got.get(0).key());
                assertArrayEquals(allBytes, got.get(0).value());
                assertEquals("", got.get(1).key());
                assertEquals(0, got.get(1).value().length);
                assertEquals("third", got.get(2).valueAsString());
                for (int i = 0; i < 3; i++) {
                    assertEquals(i, got.get(i).offset());
                    assertEquals(topic, got.get(i).topic());
                }
                assertEquals(3, c.position());
            }
        }
    }

    @Test
    void new_group_starts_at_beginning_then_resumes_at_committed_offset() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 10; i++) {
                bus.publish(topic, "k", bytes("v" + i));
            }
            try (BusConsumer c = bus.subscribe("g", topic)) {
                assertEquals(-1, c.committed());
                assertEquals(0, c.position());
                assertEquals(10, drain(c, 10).size());
                c.commit(6);
                assertEquals(6, c.committed());
            }
            // "Restart": a brand-new consumer (new connection) of the same group.
            try (EventBus again = connect(); BusConsumer c = again.subscribe("g", topic)) {
                assertEquals(6, c.position());
                List<BusRecord> rest = drain(c, 4);
                assertEquals(List.of(6L, 7L, 8L, 9L), rest.stream().map(BusRecord::offset).toList());
                assertEquals("v6", rest.get(0).valueAsString());
            }
        }
    }

    @Test
    void uncommitted_records_are_delivered_again_after_restart() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 5; i++) {
                bus.publish(topic, "k", bytes("v" + i));
            }
            try (BusConsumer c = bus.subscribe("g", topic)) {
                assertEquals(5, drain(c, 5).size());  // processed... but crashed before commit
            }
            try (BusConsumer c = bus.subscribe("g", topic)) {
                assertEquals(0, c.position());
                assertEquals(5, drain(c, 5).size());  // at-least-once: all again
            }
        }
    }

    @Test
    void consumer_groups_are_independent() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 4; i++) {
                bus.publish(topic, "k", bytes("v" + i));
            }
            try (BusConsumer a = bus.subscribe("group-a", topic)) {
                drain(a, 4);
                a.commit(4);
            }
            try (BusConsumer b = bus.subscribe("group-b", topic)) {
                assertEquals(-1, b.committed());
                assertEquals(4, drain(b, 4).size());
            }
        }
    }

    @Test
    void max_records_is_respected_and_polls_continue_where_they_stopped() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 10; i++) {
                bus.publish(topic, "k", bytes("v" + i));
            }
            try (BusConsumer c = bus.subscribe("g", topic)) {
                List<Long> seen = new ArrayList<>();
                long deadline = System.nanoTime() + WAIT.toNanos();
                while (seen.size() < 10 && System.nanoTime() < deadline) {
                    List<BusRecord> got = c.poll(Duration.ofMillis(200), 3);
                    assertTrue(got.size() <= 3, "got " + got.size());
                    got.forEach(r -> seen.add(r.offset()));
                }
                assertEquals(List.of(0L, 1L, 2L, 3L, 4L, 5L, 6L, 7L, 8L, 9L), seen);
            }
        }
    }

    @Test
    void poll_on_empty_topic_times_out_with_nothing() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            bus.publish(topic, "k", bytes("only"));
            try (BusConsumer c = bus.subscribe("g", topic)) {
                assertEquals(1, drain(c, 1).size());
                long t0 = System.nanoTime();
                assertTrue(c.poll(Duration.ofMillis(300), 10).isEmpty());
                assertTrue(System.nanoTime() - t0 < Duration.ofSeconds(5).toNanos());
            }
        }
    }

    @Test
    void poll_returns_a_record_published_while_it_waits() throws Exception {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            bus.publish(topic, "k", bytes("first"));
            try (BusConsumer c = bus.subscribe("g", topic)) {
                drain(c, 1);
                CompletableFuture<List<BusRecord>> waiting =
                        CompletableFuture.supplyAsync(() -> c.poll(Duration.ofSeconds(8), 10));
                Thread.sleep(300);
                try (EventBus other = connect()) {
                    other.publish(topic, "k", bytes("late"));
                }
                List<BusRecord> got = waiting.get();
                assertEquals(1, got.size());
                assertEquals("late", got.get(0).valueAsString());
            }
        }
    }

    @Test
    void concurrent_publishers_on_separate_connections_get_distinct_offsets() throws Exception {
        String topic = freshTopic();
        int threads = 4;
        int each = 50;
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        try {
            List<Future<List<Long>>> results = new ArrayList<>();
            for (int t = 0; t < threads; t++) {
                int id = t;
                results.add(pool.submit(() -> {
                    List<Long> offsets = new ArrayList<>();
                    try (EventBus bus = connect()) {
                        for (int i = 0; i < each; i++) {
                            offsets.add(bus.publish(topic, "t" + id, bytes(id + ":" + i)));
                        }
                    }
                    return offsets;
                }));
            }
            Set<Long> all = new TreeSet<>();
            for (Future<List<Long>> f : results) {
                all.addAll(f.get());
            }
            assertEquals(threads * each, all.size(), "duplicate offsets handed out");
            assertEquals(0L, ((TreeSet<Long>) all).first());
            assertEquals(threads * each - 1L, ((TreeSet<Long>) all).last());

            // Per producer, its own records keep their order in the log.
            try (EventBus bus = connect(); BusConsumer c = bus.subscribe("g", topic)) {
                List<BusRecord> log = drain(c, threads * each);
                assertEquals(threads * each, log.size());
                int[] next = new int[threads];
                for (BusRecord r : log) {
                    String[] parts = r.valueAsString().split(":");
                    int t = Integer.parseInt(parts[0]);
                    assertEquals(next[t]++, Integer.parseInt(parts[1]));
                }
            }
        } finally {
            pool.shutdownNow();
        }
    }

    @Test
    void half_megabyte_value_round_trips() {
        String topic = freshTopic();
        byte[] big = new byte[512 * 1024];
        new java.util.Random(7).nextBytes(big);
        try (EventBus bus = connect()) {
            bus.publish(topic, "big", big);
            try (BusConsumer c = bus.subscribe("g", topic)) {
                List<BusRecord> got = drain(c, 1);
                assertEquals(1, got.size());
                assertArrayEquals(big, got.get(0).value());
            }
        }
    }
}
