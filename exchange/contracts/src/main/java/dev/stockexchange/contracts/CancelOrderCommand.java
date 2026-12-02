package dev.stockexchange.contracts;

import java.util.Objects;

public record CancelOrderCommand(
        long commandId,
        String clientOrderId,
        long accountId,
        String symbol,
        long receivedAtNanos
) implements TradingCommand {
    public CancelOrderCommand {
        Objects.requireNonNull(clientOrderId, "clientOrderId");
        Objects.requireNonNull(symbol, "symbol");
    }
}
