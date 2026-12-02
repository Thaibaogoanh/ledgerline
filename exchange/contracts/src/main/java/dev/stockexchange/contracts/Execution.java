package dev.stockexchange.contracts;

public record Execution(
        long executionId,
        long sequence,
        long buyOrderId,
        long sellOrderId,
        long buyAccountId,
        long sellAccountId,
        String symbol,
        long price,
        long quantity
) {
}
