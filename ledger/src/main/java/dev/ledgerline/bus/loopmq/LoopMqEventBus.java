package dev.ledgerline.bus.loopmq;

import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.BusRecord;
import dev.ledgerline.bus.EventBus;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.List;

/**
 * {@link EventBus} over our C++ broker. Producers share one connection;
 * every consumer gets its own (a consumer blocks in poll, it must not hold up
 * publishes).
 *
 * <p>loopmq has no long-poll: a Fetch with nothing to return answers
 * immediately with zero records. {@link Consumer#poll} therefore re-asks with
 * a growing sleep (1 ms doubling to 50 ms) until the timeout. Kafka instead
 * parks the Fetch on the broker for up to fetch.max.wait.ms, which saves
 * those round trips; adding that is a phase 4 item (needs the epoll loop).
 */
public final class LoopMqEventBus implements EventBus {

    private static final int PARTITION = 0;

    private final String host;
    private final int port;
    private final LoopMqClient producer;

    public LoopMqEventBus(String host, int port) {
        this.host = host;
        this.port = port;
        this.producer = new LoopMqClient(host, port);
    }

    @Override
    public long publish(String topic, String key, byte[] value) {
        return producer.produce(topic, PARTITION,
                List.<byte[][]>of(new byte[][] {key.getBytes(StandardCharsets.UTF_8), value}));
    }

    @Override
    public BusConsumer subscribe(String group, String topic) {
        return new Consumer(new LoopMqClient(host, port), group, topic);
    }

    @Override
    public String name() {
        return "loopmq";
    }

    @Override
    public void close() {
        producer.close();
    }

    private static final class Consumer implements BusConsumer {
        private final LoopMqClient client;
        private final String group;
        private final String topic;
        private long position;

        Consumer(LoopMqClient client, String group, String topic) {
            this.client = client;
            this.group = group;
            this.topic = topic;
            long c = client.fetchCommittedOffset(group, topic, PARTITION);
            this.position = c < 0 ? 0 : c;
        }

        @Override
        public List<BusRecord> poll(Duration timeout, int maxRecords) {
            long deadline = System.nanoTime() + timeout.toNanos();
            long sleepMs = 1;
            while (true) {
                List<BusRecord> got = client.fetch(topic, PARTITION, position, maxRecords);
                if (!got.isEmpty()) {
                    position = got.get(got.size() - 1).offset() + 1;
                    return got;
                }
                long leftMs = (deadline - System.nanoTime()) / 1_000_000;
                if (leftMs <= 0) {
                    return List.of();
                }
                try {
                    Thread.sleep(Math.min(sleepMs, leftMs));
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return List.of();
                }
                sleepMs = Math.min(sleepMs * 2, 50);
            }
        }

        @Override
        public long position() {
            return position;
        }

        @Override
        public void commit(long nextOffset) {
            client.commitOffset(group, topic, PARTITION, nextOffset);
        }

        @Override
        public long committed() {
            return client.fetchCommittedOffset(group, topic, PARTITION);
        }

        @Override
        public void close() {
            client.close();
        }
    }
}
