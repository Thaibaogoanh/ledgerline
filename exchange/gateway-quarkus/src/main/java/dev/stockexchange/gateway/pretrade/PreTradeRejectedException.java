package dev.stockexchange.gateway.pretrade;

/**
 * Thrown when pre-trade validation rejects an order (insufficient funds,
 * risk limit exceeded, or service unavailable).
 */
public class PreTradeRejectedException extends RuntimeException {
    private final String clientOrderId;

    public PreTradeRejectedException(String clientOrderId, String message) {
        super(message);
        this.clientOrderId = clientOrderId;
    }

    public String clientOrderId() {
        return clientOrderId;
    }
}
