package dev.stockexchange.engine;

import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.Side;
import net.jqwik.api.ForAll;
import net.jqwik.api.Property;
import net.jqwik.api.constraints.IntRange;

import static org.assertj.core.api.Assertions.assertThat;

class MatchingEnginePropertiesTest {
    @Property(tries = 500)
    void matchedQuantityIsConserved(
            @ForAll @IntRange(min = 1, max = 10_000) int sellQuantity,
            @ForAll @IntRange(min = 1, max = 10_000) int buyQuantity,
            @ForAll @IntRange(min = 1, max = 1_000_000) int price
    ) {
        DeterministicMatchingEngine engine = new DeterministicMatchingEngine();
        engine.submit(new NewOrderCommand(
                1, "sell", 2, "TEST", Side.SELL, price, sellQuantity, 1
        ));
        var buy = engine.submit(new NewOrderCommand(
                2, "buy", 1, "TEST", Side.BUY, price, buyQuantity, 2
        ));

        long expected = Math.min(sellQuantity, buyQuantity);
        assertThat(buy.filledQuantity()).isEqualTo(expected);
        assertThat(buy.remainingQuantity()).isEqualTo(buyQuantity - expected);
        assertThat(buy.executions())
                .extracting(execution -> execution.quantity())
                .satisfies(quantities -> assertThat(
                        quantities.stream().mapToLong(Long::longValue).sum()
                ).isEqualTo(expected));
    }
}
