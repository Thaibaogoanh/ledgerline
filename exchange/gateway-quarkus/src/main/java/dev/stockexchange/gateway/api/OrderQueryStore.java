package dev.stockexchange.gateway.api;

import dev.stockexchange.contracts.Execution;
import dev.stockexchange.contracts.OrderResult;
import jakarta.enterprise.context.ApplicationScoped;

import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;

@ApplicationScoped
public class OrderQueryStore {
    private final Map<String, OrderResult> orders = new ConcurrentHashMap<>();
    private final List<Execution> executions = new CopyOnWriteArrayList<>();

    void record(OrderResult result) {
        orders.put(result.clientOrderId(), result);
        executions.addAll(result.executions());
    }

    OrderResult order(String clientOrderId) {
        return orders.get(clientOrderId);
    }

    List<Execution> executions() {
        return List.copyOf(executions);
    }
}
