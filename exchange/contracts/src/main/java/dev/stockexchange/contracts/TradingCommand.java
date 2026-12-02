package dev.stockexchange.contracts;

public sealed interface TradingCommand permits NewOrderCommand, CancelOrderCommand {
    long commandId();

    String clientOrderId();

    long accountId();

    String symbol();

    long receivedAtNanos();
}
