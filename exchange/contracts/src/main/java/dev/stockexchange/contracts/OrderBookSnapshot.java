package dev.stockexchange.contracts;

import java.util.List;

public record OrderBookSnapshot(
        String symbol,
        long sequence,
        List<PriceLevelView> bids,
        List<PriceLevelView> asks
) {
    public OrderBookSnapshot {
        bids = List.copyOf(bids);
        asks = List.copyOf(asks);
    }
}
