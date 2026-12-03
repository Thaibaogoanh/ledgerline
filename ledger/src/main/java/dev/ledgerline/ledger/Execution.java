package dev.ledgerline.ledger;

/**
 * A match between a buy and a sell order, as the matching engine publishes it
 * on {@code trading-executions}. Same fields as
 * {@code dev.stockexchange.contracts.Execution} in exchange/contracts.
 * Prices are integer minor units (cents), quantities whole shares: money is
 * never a double.
 */
public record Execution(
        long executionId,
        long sequence,
        long buyOrderId,
        long sellOrderId,
        long buyAccountId,
        long sellAccountId,
        String symbol,
        long price,
        long quantity) {

    public Execution {
        if (price <= 0 || quantity <= 0) {
            throw new IllegalArgumentException("price and quantity must be positive");
        }
        if (symbol == null || symbol.isEmpty()) {
            throw new IllegalArgumentException("symbol is required");
        }
    }

    /** Idempotency key: the same execution delivered twice settles once. */
    public String eventId() {
        return "exec:" + executionId;
    }

    /** price x quantity, failing loudly instead of wrapping around on overflow. */
    public long notional() {
        return Math.multiplyExact(price, quantity);
    }
}
