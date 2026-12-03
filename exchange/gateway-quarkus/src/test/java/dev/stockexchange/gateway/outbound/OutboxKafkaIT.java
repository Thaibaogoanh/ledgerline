package dev.stockexchange.gateway.outbound;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;

import java.nio.file.Path;
import java.time.Duration;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import org.apache.kafka.clients.consumer.ConsumerConfig;
import org.apache.kafka.clients.consumer.ConsumerRecord;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.clients.producer.KafkaProducer;
import org.apache.kafka.clients.producer.ProducerConfig;
import org.apache.kafka.common.serialization.StringDeserializer;
import org.apache.kafka.common.serialization.StringSerializer;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * Outbox + relay against a real Kafka-compatible broker (Redpanda in CI/dev).
 * Opt-in: set LEDGERLINE_KAFKA_BOOTSTRAP, e.g. 127.0.0.1:19092.
 *
 * <p>Scenario: the gateway produces while the broker is unreachable. Every
 * relay round fails, nothing is lost, the cursor does not move. The gateway
 * then restarts (new process: outbox reopened from disk) with the broker
 * back: all results reach the topic, in order.
 */
class OutboxKafkaIT {

    @TempDir
    Path dir;

    @Test
    void results_produced_during_a_broker_outage_arrive_after_restart() throws Exception {
        String bootstrap = System.getenv("LEDGERLINE_KAFKA_BOOTSTRAP");
        assumeTrue(bootstrap != null && !bootstrap.isBlank(), "LEDGERLINE_KAFKA_BOOTSTRAP not set");
        String topic = "outbox-it-" + System.nanoTime();
        int n = 300;

        // ---- phase 1: broker unreachable (nothing listens on port 1) -------
        try (FileOutbox outbox = new FileOutbox(dir, 1 << 20);
             KafkaProducer<String, String> dead = producer("127.0.0.1:1", 1_000)) {
            for (int i = 0; i < n; i++) {
                outbox.append(topic, "ACME", "exec-" + i);
            }
            OutboxRelay relay = new OutboxRelay(outbox, AsyncResultPublisher.kafkaSender(dead, 2_000), 100);
            assertEquals(-1, relay.runOnce());
            assertEquals(-1, relay.runOnce());
            assertEquals(0, outbox.cursor(), "nothing acknowledged, nothing marked");
            assertEquals(n, outbox.pendingCount());
        }   // "crash": the process goes away with everything still pending

        // ---- phase 2: restart, broker is back -----------------------------
        try (FileOutbox outbox = new FileOutbox(dir, 1 << 20);
             KafkaProducer<String, String> live = producer(bootstrap, 30_000)) {
            assertEquals(n, outbox.pendingCount(), "recovered from disk");
            OutboxRelay relay = new OutboxRelay(outbox, AsyncResultPublisher.kafkaSender(live, 30_000), 100);
            while (relay.runOnce() > 0) {
                // drain
            }
            assertEquals(n, outbox.cursor());
            assertEquals(0, outbox.pendingCount());
        }

        // ---- verify on the broker -----------------------------------------
        Properties c = new Properties();
        c.put(ConsumerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrap);
        c.put(ConsumerConfig.GROUP_ID_CONFIG, topic + "-check");
        c.put(ConsumerConfig.AUTO_OFFSET_RESET_CONFIG, "earliest");
        c.put(ConsumerConfig.KEY_DESERIALIZER_CLASS_CONFIG, StringDeserializer.class);
        c.put(ConsumerConfig.VALUE_DESERIALIZER_CLASS_CONFIG, StringDeserializer.class);
        int seen = 0;
        int expectedNext = 0;
        Set<String> distinct = new HashSet<>();
        try (KafkaConsumer<String, String> consumer = new KafkaConsumer<>(c)) {
            consumer.subscribe(List.of(topic));
            long deadline = System.nanoTime() + Duration.ofSeconds(30).toNanos();
            while (distinct.size() < n && System.nanoTime() < deadline) {
                for (ConsumerRecord<String, String> r : consumer.poll(Duration.ofMillis(500))) {
                    seen++;
                    if (distinct.add(r.value())) {
                        // first occurrences arrive in outbox order (one key = one partition)
                        assertEquals("exec-" + expectedNext, r.value());
                        expectedNext++;
                    }
                }
            }
        }
        assertEquals(n, distinct.size(), "every result reached the broker");
        assertTrue(seen >= n);
        System.out.printf("outbox IT: %d results, %d records on the topic (%d duplicates)%n",
                n, seen, seen - n);
    }

    private static KafkaProducer<String, String> producer(String bootstrap, int deliveryTimeoutMs) {
        return new KafkaProducer<>(Map.of(
                ProducerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrap,
                ProducerConfig.KEY_SERIALIZER_CLASS_CONFIG, StringSerializer.class,
                ProducerConfig.VALUE_SERIALIZER_CLASS_CONFIG, StringSerializer.class,
                ProducerConfig.ACKS_CONFIG, "all",
                ProducerConfig.ENABLE_IDEMPOTENCE_CONFIG, true,
                ProducerConfig.MAX_BLOCK_MS_CONFIG, 1_000,
                ProducerConfig.REQUEST_TIMEOUT_MS_CONFIG, Math.min(deliveryTimeoutMs, 30_000),
                ProducerConfig.DELIVERY_TIMEOUT_MS_CONFIG, deliveryTimeoutMs + 1_000));
    }
}
