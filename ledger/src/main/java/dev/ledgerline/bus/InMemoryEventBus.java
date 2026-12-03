package dev.ledgerline.bus;

import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Reference implementation of the {@link EventBus} contract: a list per topic
 * and a map of committed offsets, behind one lock. "Durable" means "lives as
 * long as this object", which is enough to test consumer restarts: a new
 * {@link #subscribe} call is a restarted consumer.
 */
public final class InMemoryEventBus implements EventBus {

    private final ReentrantLock lock = new ReentrantLock();
    private final Condition appended = lock.newCondition();
    private final Map<String, List<BusRecord>> topics = new HashMap<>();
    private final Map<String, Long> committed = new HashMap<>();

    @Override
    public long publish(String topic, String key, byte[] value) {
        lock.lock();
        try {
            List<BusRecord> log = topics.computeIfAbsent(topic, t -> new ArrayList<>());
            long offset = log.size();
            log.add(new BusRecord(topic, 0, offset, key, value.clone()));
            appended.signalAll();
            return offset;
        } finally {
            lock.unlock();
        }
    }

    @Override
    public BusConsumer subscribe(String group, String topic) {
        return new Consumer(group, topic);
    }

    @Override
    public String name() {
        return "inmemory";
    }

    @Override
    public void close() {}

    private final class Consumer implements BusConsumer {
        private final String key;
        private final String topic;
        private long position;

        Consumer(String group, String topic) {
            this.key = group + "\u0000" + topic;
            this.topic = topic;
            long c = committed();
            this.position = c < 0 ? 0 : c;
        }

        @Override
        public List<BusRecord> poll(Duration timeout, int maxRecords) {
            long deadline = System.nanoTime() + timeout.toNanos();
            lock.lock();
            try {
                while (true) {
                    List<BusRecord> log = topics.getOrDefault(topic, List.of());
                    if (position < log.size()) {
                        int end = (int) Math.min(log.size(), position + maxRecords);
                        List<BusRecord> out = new ArrayList<>(log.subList((int) position, end));
                        position = end;
                        return out;
                    }
                    long left = deadline - System.nanoTime();
                    if (left <= 0) {
                        return List.of();
                    }
                    appended.await(left, TimeUnit.NANOSECONDS);
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return List.of();
            } finally {
                lock.unlock();
            }
        }

        @Override
        public long position() {
            return position;
        }

        @Override
        public void commit(long nextOffset) {
            lock.lock();
            try {
                committed.put(key, nextOffset);
            } finally {
                lock.unlock();
            }
        }

        @Override
        public long committed() {
            lock.lock();
            try {
                return committed.getOrDefault(key, -1L);
            } finally {
                lock.unlock();
            }
        }

        @Override
        public void close() {}
    }
}
