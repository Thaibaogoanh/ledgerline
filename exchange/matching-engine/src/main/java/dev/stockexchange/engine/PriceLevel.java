package dev.stockexchange.engine;

final class PriceLevel {
    final long price;
    long totalQuantity;
    int orderCount;
    EngineOrder head;
    EngineOrder tail;

    PriceLevel(long price) {
        this.price = price;
    }

    void addLast(EngineOrder order) {
        order.level = this;
        order.previous = tail;
        order.next = null;
        if (tail == null) {
            head = order;
        } else {
            tail.next = order;
        }
        tail = order;
        totalQuantity += order.remainingQuantity;
        orderCount++;
    }

    void remove(EngineOrder order) {
        if (order.previous == null) {
            head = order.next;
        } else {
            order.previous.next = order.next;
        }
        if (order.next == null) {
            tail = order.previous;
        } else {
            order.next.previous = order.previous;
        }
        totalQuantity -= order.remainingQuantity;
        orderCount--;
        order.previous = null;
        order.next = null;
        order.level = null;
    }

    void execute(long quantity) {
        totalQuantity -= quantity;
    }

    boolean isEmpty() {
        return orderCount == 0;
    }
}
