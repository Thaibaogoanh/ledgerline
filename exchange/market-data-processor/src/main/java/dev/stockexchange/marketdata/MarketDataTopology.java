package dev.stockexchange.marketdata;

import dev.stockexchange.contracts.Execution;
import org.apache.kafka.common.serialization.Serdes;
import org.apache.kafka.streams.KeyValue;
import org.apache.kafka.streams.StreamsBuilder;
import org.apache.kafka.streams.Topology;
import org.apache.kafka.streams.kstream.Consumed;
import org.apache.kafka.streams.kstream.Grouped;
import org.apache.kafka.streams.kstream.Materialized;
import org.apache.kafka.streams.kstream.Produced;
import org.apache.kafka.streams.kstream.TimeWindows;
import org.apache.kafka.streams.kstream.Windowed;
import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;
import org.springframework.kafka.support.serializer.JsonSerde;

import java.time.Duration;

@Configuration
public class MarketDataTopology {
    public static final String EXECUTIONS_TOPIC = "trading-executions";
    public static final String CANDLES_TOPIC = "market-data-candles-1m";

    @Bean
    Topology topology() {
        StreamsBuilder builder = new StreamsBuilder();
        JsonSerde<Execution> executionSerde = new JsonSerde<>(Execution.class);
        JsonSerde<Candle> candleSerde = new JsonSerde<>(Candle.class);

        builder.stream(
                        EXECUTIONS_TOPIC,
                        Consumed.with(Serdes.String(), executionSerde)
                )
                .selectKey((ignored, execution) -> execution.symbol())
                .groupByKey(Grouped.with(Serdes.String(), executionSerde))
                .windowedBy(TimeWindows.ofSizeWithNoGrace(Duration.ofMinutes(1)))
                .aggregate(
                        Candle::empty,
                        (symbol, execution, candle) -> candle.add(execution),
                        Materialized.with(Serdes.String(), candleSerde)
                )
                .toStream()
                .map((Windowed<String> key, Candle candle) -> KeyValue.pair(
                        key.key() + ":" + key.window().start(),
                        candle
                ))
                .to(CANDLES_TOPIC, Produced.with(Serdes.String(), candleSerde));

        return builder.build();
    }
}
