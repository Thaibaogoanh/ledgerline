package dev.stockexchange.benchmark;

import dev.stockexchange.contracts.Side;

public record BenchmarkOrder(
        String clientOrderId,
        long accountId,
        String symbol,
        Side side,
        long price,
        long quantity
) {
}
