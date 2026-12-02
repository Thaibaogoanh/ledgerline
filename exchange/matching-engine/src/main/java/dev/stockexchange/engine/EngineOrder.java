package dev.stockexchange.engine;

import dev.stockexchange.contracts.OrderStatus;
import dev.stockexchange.contracts.Side;

final class EngineOrder {
    final long orderId;
    final String clientOrderId;
    final long accountId;
    final String symbol;
    final Side side;
    final long price;
    final long quantity;
    final long acceptedSequence;
    long remainingQuantity;
    OrderStatus status;
    EngineOrder previous;
    EngineOrder next;
    PriceLevel level;

    EngineOrder(
            long orderId,
            String clientOrderId,
            long accountId,
            String symbol,
            Side side,
            long price,
            long quantity,
            long acceptedSequence
    ) {
        this.orderId = orderId;
        this.clientOrderId = clientOrderId;
        this.accountId = accountId;
        this.symbol = symbol;
        this.side = side;
        this.price = price;
        this.quantity = quantity;
        this.remainingQuantity = quantity;
        this.acceptedSequence = acceptedSequence;
        this.status = OrderStatus.ACCEPTED;
    }

    long filledQuantity() {
        return quantity - remainingQuantity;
    }

    String lookupKey() {
        return lookupKey(accountId, clientOrderId);
    }

    static String lookupKey(long accountId, String clientOrderId) {
        return accountId + "\u0000" + clientOrderId;
    }
}
