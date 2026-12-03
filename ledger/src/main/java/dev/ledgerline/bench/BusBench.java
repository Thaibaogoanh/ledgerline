package dev.ledgerline.bench;

import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.BusRecord;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.EventBuses;
import java.nio.ByteBuffer;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.locks.LockSupport;

/**
 * The same workload through the {@link EventBus} port against any adapter,
 * so loopmq and Redpanda are measured by identical client code.
 *
 * <pre>
 *   BusBench --bus loopmq://127.0.0.1:9092 [--threads 16] [--records 4000] [--size 200]
 *            [--e2e 300] [--interval-ms 3]
 * </pre>
 *
 * <p>produce: {@code threads} publishers, each with its OWN bus instance
 * (= own connection), each publish waits for its acknowledgement. With
 * loopmq "every" and Kafka acks=all the acknowledgement means durable, so
 * this is durable records/s under concurrency.
 *
 * <p>e2e: one publisher (one record every interval), one consumer in
 * {@code poll}; latency = publish start to the record leaving poll().
 */
public final class BusBench {
    private BusBench() {}

    public static void main(String[] args) throws Exception {
        Map<String, String> o = new HashMap<>(Map.of(
                "threads", "16", "records", "4000", "size", "200", "e2e", "300", "interval-ms", "3"));
        for (int i = 0; i + 1 < args.length; i += 2) {
            o.put(args[i].replaceFirst("^--", ""), args[i + 1]);
        }
        String uri = o.get("bus");
        if (uri == null) {
            System.err.println("usage: BusBench --bus URI [--threads N] [--records M] [--size B] [--e2e C] [--interval-ms I]");
            System.exit(2);
        }
        produce(uri, Integer.parseInt(o.get("threads")), Integer.parseInt(o.get("records")),
                Integer.parseInt(o.get("size")));
        e2e(uri, Integer.parseInt(o.get("e2e")), Integer.parseInt(o.get("interval-ms")));
    }

    static void produce(String uri, int threads, int records, int size) throws Exception {
        String topic = "bench-produce-" + System.nanoTime();
        byte[] value = new byte[size];
        int perThread = records / threads;
        // Warm-up (topic creation, connections, JIT) outside the measurement.
        try (EventBus bus = EventBuses.open(uri)) {
            for (int i = 0; i < 50; i++) {
                bus.publish(topic, "w", value);
            }
        }
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        List<Future<long[]>> futures = new ArrayList<>();
        long t0 = System.nanoTime();
        for (int t = 0; t < threads; t++) {
            futures.add(pool.submit(() -> {
                long[] lat = new long[perThread];
                try (EventBus bus = EventBuses.open(uri)) {
                    for (int i = 0; i < perThread; i++) {
                        long s = System.nanoTime();
                        bus.publish(topic, "k", value);
                        lat[i] = System.nanoTime() - s;
                    }
                }
                return lat;
            }));
        }
        long[] all = new long[perThread * threads];
        int k = 0;
        for (Future<long[]> f : futures) {
            for (long v : f.get()) {
                all[k++] = v;
            }
        }
        double secs = (System.nanoTime() - t0) / 1e9;
        pool.shutdown();
        Arrays.sort(all);
        System.out.printf("%s produce threads=%d records=%d size=%dB: %.0f records/s, ack p50=%.2fms p99=%.2fms%n",
                busName(uri), threads, all.length, size, all.length / secs, ms(all, 50), ms(all, 99));
    }

    static void e2e(String uri, int count, int intervalMs) throws Exception {
        String topic = "bench-e2e-" + System.nanoTime();
        long[] lat = new long[count];
        try (EventBus pub = EventBuses.open(uri); EventBus sub = EventBuses.open(uri)) {
            pub.publish(topic, "w", ByteBuffer.allocate(8).putLong(-1).array());  // creates the topic
            BusConsumer c = sub.subscribe("bench", topic);
            Thread consumer = new Thread(() -> {
                int got = 0;
                while (got < count) {
                    for (BusRecord r : c.poll(Duration.ofSeconds(1), 100)) {
                        long sent = ByteBuffer.wrap(r.value()).getLong();
                        if (sent >= 0) {
                            lat[got++] = System.nanoTime() - sent;
                        }
                    }
                }
            });
            consumer.start();
            Thread.sleep(500);  // consumer is subscribed and waiting
            long due = System.nanoTime();
            for (int i = 0; i < count; i++) {
                due += intervalMs * 1_000_000L;
                long wait = due - System.nanoTime();
                if (wait > 0) {
                    LockSupport.parkNanos(wait);
                }
                pub.publish(topic, "k", ByteBuffer.allocate(8).putLong(System.nanoTime()).array());
            }
            consumer.join(30_000);
            c.close();
        }
        Arrays.sort(lat);
        System.out.printf("%s e2e records=%d interval=%dms: publish->poll p50=%.2fms p99=%.2fms%n",
                busName(uri), count, intervalMs, ms(lat, 50), ms(lat, 99));
    }

    private static double ms(long[] sorted, double pct) {
        if (sorted.length == 0) {
            return 0;
        }
        return sorted[(int) Math.min(sorted.length - 1, Math.round(pct / 100.0 * (sorted.length - 1)))] / 1e6;
    }

    private static String busName(String uri) {
        return uri.substring(0, uri.indexOf(':'));
    }
}
