package dev.stockexchange.engine;

import dev.stockexchange.contracts.PriceLevelView;
import dev.stockexchange.contracts.Side;

import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.NavigableMap;
import java.util.TreeMap;

final class SymbolOrderBook {
    private final NavigableMap<Long, PriceLevel> bids =
            new TreeMap<>(Comparator.reverseOrder());
    private final NavigableMap<Long, PriceLevel> asks = new TreeMap<>();
    private final Map<String, EngineOrder> activeOrders = new HashMap<>();

    NavigableMap<Long, PriceLevel> opposite(Side side) {
        return side == Side.BUY ? asks : bids;
    }

    NavigableMap<Long, PriceLevel> sameSide(Side side) {
        return side == Side.BUY ? bids : asks;
    }

    void rest(EngineOrder order) {
        PriceLevel level = sameSide(order.side)
                .computeIfAbsent(order.price, PriceLevel::new);
        level.addLast(order);
        activeOrders.put(order.lookupKey(), order);
    }

    EngineOrder find(long accountId, String clientOrderId) {
        return activeOrders.get(EngineOrder.lookupKey(accountId, clientOrderId));
    }

    void remove(EngineOrder order) {
        PriceLevel level = order.level;
        NavigableMap<Long, PriceLevel> side = sameSide(order.side);
        level.remove(order);
        activeOrders.remove(order.lookupKey());
        if (level.isEmpty()) {
            side.remove(level.price);
        }
    }

    void removeFilled(EngineOrder order) {
        PriceLevel level = order.level;
        NavigableMap<Long, PriceLevel> side = sameSide(order.side);
        level.remove(order);
        activeOrders.remove(order.lookupKey());
        if (level.isEmpty()) {
            side.remove(level.price);
        }
    }

    List<PriceLevelView> bids(int depth) {
        return levels(bids, depth);
    }

    List<PriceLevelView> asks(int depth) {
        return levels(asks, depth);
    }

    private static List<PriceLevelView> levels(
            NavigableMap<Long, PriceLevel> levels,
            int depth
    ) {
        List<PriceLevelView> result = new ArrayList<>(Math.min(depth, levels.size()));
        int count = 0;
        for (PriceLevel level : levels.values()) {
            if (count++ == depth) {
                break;
            }
            result.add(new PriceLevelView(
                    level.price,
                    level.totalQuantity,
                    level.orderCount
            ));
        }
        return result;
    }
}
