package dev.stockexchange.marketdata;

import dev.stockexchange.contracts.Execution;
import org.apache.kafka.common.serialization.Serdes;
import org.apache.kafka.streams.StreamsConfig;
import org.apache.kafka.streams.TestInputTopic;
import org.apache.kafka.streams.TestOutputTopic;
import org.apache.kafka.streams.TopologyTestDriver;
import org.junit.jupiter.api.Test;
import org.springframework.kafka.support.serializer.JsonSerde;

import java.time.Instant;
import java.util.Properties;

import static org.assertj.core.api.Assertions.assertThat;

class MarketDataTopologyTest {
    @Test
    void aggregatesOneMinuteOhlcv() {
        Properties properties = new Properties();
        properties.put(StreamsConfig.APPLICATION_ID_CONFIG, "test");
        properties.put(StreamsConfig.BOOTSTRAP_SERVERS_CONFIG, "dummy:9092");

        JsonSerde<Execution> executionSerde = new JsonSerde<>(Execution.class);
        JsonSerde<Candle> candleSerde = new JsonSerde<>(Candle.class);
        try (TopologyTestDriver driver = new TopologyTestDriver(
                new MarketDataTopology().topology(),
                properties
        )) {
            TestInputTopic<String, Execution> input = driver.createInputTopic(
                    MarketDataTopology.EXECUTIONS_TOPIC,
                    Serdes.String().serializer(),
                    executionSerde.serializer(),
                    Instant.parse("2026-01-01T00:00:01Z"),
                    java.time.Duration.ofSeconds(1)
            );
            TestOutputTopic<String, Candle> output = driver.createOutputTopic(
                    MarketDataTopology.CANDLES_TOPIC,
                    Serdes.String().deserializer(),
                    candleSerde.deserializer()
            );

            input.pipeInput("1", execution(1, 100, 2));
            input.pipeInput("2", execution(2, 110, 3));
            input.pipeInput("3", execution(3, 90, 4));

            Candle last = output.readValuesToList().getLast();
            assertThat(last.open()).isEqualTo(100);
            assertThat(last.high()).isEqualTo(110);
            assertThat(last.low()).isEqualTo(90);
            assertThat(last.close()).isEqualTo(90);
            assertThat(last.volume()).isEqualTo(9);
            assertThat(last.trades()).isEqualTo(3);
        }
    }

    private static Execution execution(long id, long price, long quantity) {
        return new Execution(
                id, id, 1, 2, 10, 20, "AAPL", price, quantity
        );
    }
}
