package dev.stockexchange.contracts;

import java.util.List;

public record OrderResult(
        long sequence,
        long orderId,
        String clientOrderId,
        long accountId,
        String symbol,
        Side side,
        long price,
        OrderStatus status,
        RejectReason rejectReason,
        long originalQuantity,
        long filledQuantity,
        long remainingQuantity,
        List<Execution> executions
) {
    public OrderResult {
        executions = List.copyOf(executions);
    }

    public boolean accepted() {
        return rejectReason == RejectReason.NONE;
    }
}
