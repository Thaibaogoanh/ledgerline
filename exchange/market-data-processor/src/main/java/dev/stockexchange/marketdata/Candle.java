package dev.stockexchange.marketdata;

import dev.stockexchange.contracts.Execution;

public record Candle(
        String symbol,
        long open,
        long high,
        long low,
        long close,
        long volume,
        long trades
) {
    static Candle empty() {
        return new Candle("", 0, 0, 0, 0, 0, 0);
    }

    Candle add(Execution execution) {
        if (trades == 0) {
            return new Candle(
                    execution.symbol(),
                    execution.price(),
                    execution.price(),
                    execution.price(),
                    execution.price(),
                    execution.quantity(),
                    1
            );
        }
        return new Candle(
                symbol,
                open,
                Math.max(high, execution.price()),
                Math.min(low, execution.price()),
                execution.price(),
                Math.addExact(volume, execution.quantity()),
                trades + 1
        );
    }
}
