package dev.ledgerline.settlement;

import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.kafka.KafkaEventBus;
import dev.ledgerline.testsupport.ServerProcess;
import org.junit.jupiter.api.BeforeAll;

/** Pipeline on Kafka/Redpanda -> worker -> loopdb-server. Needs KAFKA_BOOTSTRAP. */
class KafkaPipelineTest extends SettlementPipelineContract {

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
