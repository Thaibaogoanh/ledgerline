package dev.stockexchange.gateway.outbound;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.contracts.Execution;
import dev.stockexchange.contracts.OrderResult;
import io.quarkus.runtime.ShutdownEvent;
import io.quarkus.runtime.StartupEvent;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import org.apache.kafka.clients.producer.KafkaProducer;
import org.apache.kafka.clients.producer.Producer;
import org.apache.kafka.clients.producer.ProducerConfig;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.apache.kafka.clients.producer.RecordMetadata;
import org.apache.kafka.common.serialization.StringSerializer;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.jboss.logging.Logger;

import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.LongAdder;
import java.util.concurrent.locks.LockSupport;

/**
 * Keeps Kafka off the request/matching thread WITHOUT losing results.
 *
 * <pre>
 *   request thread: publish(result)
 *       └─ outbox.append(order result), outbox.append(each execution)   OS write, no fsync, no network
 *   relay thread (one):
 *       └─ outbox.sync()  →  send batch  →  wait for every ACK  →  move cursor
 * </pre>
 *
 * The previous version put results in an in-memory queue and sent them
 * fire-and-forget: a full queue dropped results, a crash lost the queue, and a
 * failed send was only logged. Now every result is in a file before
 * {@code publish} returns, and the cursor only passes an entry after Kafka
 * acknowledged it. Delivery is at-least-once; the ledger is idempotent per
 * execution id, so a re-sent execution is harmless.
 */
@ApplicationScoped
public class AsyncResultPublisher {
    private static final Logger LOG =
            Logger.getLogger(AsyncResultPublisher.class);

    private static final int BATCH = 500;
    private static final long COMPACT_BYTES = 64L << 20;
    private static final long ACK_TIMEOUT_MS = 30_000;

    @Inject
    ObjectMapper objectMapper;

    @Inject
    @ConfigProperty(name = "gateway.kafka.enabled")
    boolean enabled;

    @Inject
    @ConfigProperty(name = "gateway.kafka.bootstrap-servers")
    String bootstrapServers;

    @Inject
    @ConfigProperty(name = "gateway.kafka.outbox-dir")
    String outboxDir;

    @Inject
    @ConfigProperty(name = "gateway.kafka.order-results-topic", defaultValue = "trading-order-results")
    String orderResultsTopic;

    @Inject
    @ConfigProperty(name = "gateway.kafka.executions-topic", defaultValue = "trading-executions")
    String executionsTopic;

    private final AtomicBoolean running = new AtomicBoolean();
    private final LongAdder rejectedPublishes = new LongAdder();
    private FileOutbox outbox;
    private OutboxRelay relay;
    private KafkaProducer<String, String> producer;
    private volatile Thread worker;

    void start(@Observes StartupEvent ignored) {
        if (!enabled) {
            return;
        }
        outbox = new FileOutbox(Path.of(outboxDir), COMPACT_BYTES);
        if (outbox.pendingCount() > 0) {
            LOG.infof("Outbox recovered %d unpublished results, resending", outbox.pendingCount());
        }
        producer = new KafkaProducer<>(producerProperties(bootstrapServers));
        relay = new OutboxRelay(outbox, kafkaSender(producer, ACK_TIMEOUT_MS), BATCH);
        running.set(true);
        worker = Thread.ofPlatform()
                .name("outbox-relay")
                .daemon(true)
                .start(this::relayLoop);
    }

    void stop(@Observes ShutdownEvent ignored) {
        running.set(false);
        Thread current = worker;
        if (current != null) {
            LockSupport.unpark(current);
            try {
                current.join(Duration.ofSeconds(5).toMillis());
            } catch (InterruptedException exception) {
                Thread.currentThread().interrupt();
            }
        }
        KafkaProducer<String, String> currentProducer = producer;
        if (currentProducer != null) {
            currentProducer.close(Duration.ofSeconds(5));
        }
        if (outbox != null) {
            outbox.sync();   // whatever is still pending is resent at the next start
            outbox.close();
        }
    }

    public void publish(OrderResult result) {
        if (!enabled) {
            return;
        }
        try {
            outbox.append(orderResultsTopic, result.clientOrderId(), json(result));
            for (Execution execution : result.executions()) {
                outbox.append(executionsTopic, execution.symbol(), json(execution));
            }
        } catch (RuntimeException exception) {
            // Disk full or I/O error: the order itself is already decided by
            // the engine; the operator must replay it from the journal.
            rejectedPublishes.increment();
            LOG.errorf(exception, "Outbox append failed at order sequence %d; journal replay is required",
                    result.sequence());
            return;
        }
        Thread relayThread = worker;
        if (relayThread != null) {
            LockSupport.unpark(relayThread);
        }
    }

    public long rejectedPublishes() {
        return rejectedPublishes.sum();
    }

    public long outboxPending() {
        return outbox == null ? 0 : outbox.pendingCount();
    }

    private void relayLoop() {
        long backoffMs = 100;
        while (running.get()) {
            int n;
            try {
                n = relay.runOnce();
            } catch (RuntimeException exception) {
                LOG.error("Outbox relay failed", exception);
                n = -1;
            }
            if (n > 0) {
                backoffMs = 100;
            } else if (n == 0) {
                LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(50));   // publish() unparks
            } else {
                Throwable cause = relay.lastError();
                LOG.warnf("Kafka did not acknowledge the outbox batch; retrying in %d ms (%d pending): %s",
                        backoffMs, outbox.pendingCount(), cause == null ? "-" : rootCause(cause));
                LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(backoffMs));
                backoffMs = Math.min(backoffMs * 2, 5_000);
            }
        }
    }

    /**
     * The production producer settings, shared with OutboxKafkaIT so the test
     * exercises exactly this configuration (a test-only producer once hid a
     * missing lz4 library).
     */
    static Properties producerProperties(String bootstrapServers) {
        Properties properties = new Properties();
        properties.put(ProducerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrapServers);
        properties.put(ProducerConfig.KEY_SERIALIZER_CLASS_CONFIG, StringSerializer.class);
        properties.put(ProducerConfig.VALUE_SERIALIZER_CLASS_CONFIG, StringSerializer.class);
        properties.put(ProducerConfig.ACKS_CONFIG, "all");
        properties.put(ProducerConfig.ENABLE_IDEMPOTENCE_CONFIG, true);
        properties.put(ProducerConfig.COMPRESSION_TYPE_CONFIG, "lz4");
        // Default 60 s: during an outage every relay round would block that long.
        properties.put(ProducerConfig.MAX_BLOCK_MS_CONFIG, 5_000);
        return properties;
    }

    /**
     * Sends the whole batch (the producer pipelines it), then waits for every
     * acknowledgement. Any failure or timeout throws: the relay keeps the cursor.
     */
    static OutboxRelay.Sender kafkaSender(Producer<String, String> producer, long ackTimeoutMs) {
        return batch -> {
            List<Future<RecordMetadata>> acks = new ArrayList<>(batch.size());
            for (FileOutbox.Entry e : batch) {
                Future<RecordMetadata> ack = producer.send(new ProducerRecord<>(e.topic(), e.key(), e.value()));
                if (ack.isDone()) {
                    // Already failed (typically: no metadata after max.block.ms because
                    // the broker is down). Abort now instead of paying that wait once
                    // per record of the batch.
                    ack.get();
                }
                acks.add(ack);
            }
            for (Future<RecordMetadata> ack : acks) {
                ack.get(ackTimeoutMs, TimeUnit.MILLISECONDS);
            }
        };
    }

    private static String rootCause(Throwable t) {
        while (t.getCause() != null && t.getCause() != t) {
            t = t.getCause();
        }
        return t.getClass().getSimpleName() + ": " + t.getMessage();
    }

    private String json(Object value) {
        try {
            return objectMapper.writeValueAsString(value);
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException("Cannot encode Kafka payload", exception);
        }
    }
}
