package dev.ledgerline.bus;

import dev.ledgerline.bus.kafka.KafkaEventBus;
import dev.ledgerline.testsupport.ServerProcess;
import org.junit.jupiter.api.BeforeAll;

/**
 * The contract against Kafka or Redpanda. Needs KAFKA_BOOTSTRAP, e.g.
 * {@code KAFKA_BOOTSTRAP=127.0.0.1:19092} with exchange/compose.yml up.
 * CI runs it against a Redpanda service container.
 */
class KafkaEventBusTest extends EventBusContract {

    static String bootstrap;

    @BeforeAll
    static void needKafka() {
        bootstrap = System.getenv("KAFKA_BOOTSTRAP");
        ServerProcess.need("kafka", bootstrap != null && !bootstrap.isBlank(), "KAFKA_BOOTSTRAP is not set");
    }

    @Override
    protected EventBus connect() {
        return new KafkaEventBus(bootstrap);
    }
}
