package dev.stockexchange.contracts;

import java.util.Objects;

public record NewOrderCommand(
        long commandId,
        String clientOrderId,
        long accountId,
        String symbol,
        Side side,
        long price,
        long quantity,
        long receivedAtNanos
) implements TradingCommand {
    public NewOrderCommand {
        Objects.requireNonNull(clientOrderId, "clientOrderId");
        Objects.requireNonNull(symbol, "symbol");
        Objects.requireNonNull(side, "side");
    }
}
