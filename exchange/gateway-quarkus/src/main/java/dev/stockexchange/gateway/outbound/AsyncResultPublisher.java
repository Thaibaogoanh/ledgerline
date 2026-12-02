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
import org.apache.kafka.clients.producer.ProducerConfig;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.apache.kafka.common.serialization.StringSerializer;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.jboss.logging.Logger;

import java.time.Duration;
import java.util.Properties;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.LongAdder;

/**
 * Keeps Kafka off the request/matching thread. Aeron Archive remains the replayable
 * source; this bridge can be restarted and backfilled from the archive.
 */
@ApplicationScoped
public class AsyncResultPublisher {
    private static final Logger LOG =
            Logger.getLogger(AsyncResultPublisher.class);

    @Inject
    ObjectMapper objectMapper;

    @Inject
    @ConfigProperty(name = "gateway.kafka.enabled")
    boolean enabled;

    @Inject
    @ConfigProperty(name = "gateway.kafka.bootstrap-servers")
    String bootstrapServers;

    @Inject
    @ConfigProperty(name = "gateway.kafka.queue-capacity")
    int queueCapacity;

    private final AtomicBoolean running = new AtomicBoolean();
    private final LongAdder rejectedPublishes = new LongAdder();
    private ArrayBlockingQueue<OrderResult> queue;
    private KafkaProducer<String, String> producer;
    private Thread worker;

    void start(@Observes StartupEvent ignored) {
        if (!enabled) {
            return;
        }
        queue = new ArrayBlockingQueue<>(queueCapacity);
        Properties properties = new Properties();
        properties.put(ProducerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrapServers);
        properties.put(ProducerConfig.KEY_SERIALIZER_CLASS_CONFIG, StringSerializer.class);
        properties.put(ProducerConfig.VALUE_SERIALIZER_CLASS_CONFIG, StringSerializer.class);
        properties.put(ProducerConfig.ACKS_CONFIG, "all");
        properties.put(ProducerConfig.ENABLE_IDEMPOTENCE_CONFIG, true);
        properties.put(ProducerConfig.COMPRESSION_TYPE_CONFIG, "lz4");
        producer = new KafkaProducer<>(properties);
        running.set(true);
        worker = Thread.ofPlatform()
                .name("kafka-result-bridge")
                .daemon(true)
                .start(this::drain);
    }

    void stop(@Observes ShutdownEvent ignored) {
        running.set(false);
        Thread current = worker;
        if (current != null) {
            current.interrupt();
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
    }

    public void publish(OrderResult result) {
        if (!enabled) {
            return;
        }
        if (!queue.offer(result)) {
            rejectedPublishes.increment();
            LOG.errorf(
                    "Kafka bridge queue is full at order sequence %d; " +
                            "archive replay is required",
                    result.sequence()
            );
        }
    }

    public long rejectedPublishes() {
        return rejectedPublishes.sum();
    }

    private void drain() {
        while (running.get() || !queue.isEmpty()) {
            try {
                OrderResult result = queue.take();
                producer.send(new ProducerRecord<>(
                        "trading-order-results",
                        result.clientOrderId(),
                        json(result)
                ));
                for (Execution execution : result.executions()) {
                    producer.send(new ProducerRecord<>(
                            "trading-executions",
                            execution.symbol(),
                            json(execution)
                    ));
                }
            } catch (InterruptedException exception) {
                Thread.currentThread().interrupt();
                return;
            } catch (RuntimeException exception) {
                LOG.error("Unable to publish trading result", exception);
            }
        }
    }

    private String json(Object value) {
        try {
            return objectMapper.writeValueAsString(value);
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException("Cannot encode Kafka payload", exception);
        }
    }
}
