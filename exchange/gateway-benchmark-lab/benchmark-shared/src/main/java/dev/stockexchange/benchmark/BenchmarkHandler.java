package dev.stockexchange.benchmark;

import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingPort;
import dev.stockexchange.engine.DisruptorTradingService;

import java.util.concurrent.atomic.AtomicLong;

public final class BenchmarkHandler implements AutoCloseable {
    private final TradingPort tradingPort;
    private final AtomicLong commandIds = new AtomicLong();

    public BenchmarkHandler() {
        this.tradingPort = new DisruptorTradingService();
    }

    public OrderResult handle(BenchmarkOrder order) {
        long id = commandIds.incrementAndGet();
        return tradingPort.submit(new NewOrderCommand(
                id,
                order.clientOrderId(),
                order.accountId(),
                order.symbol(),
                order.side(),
                order.price(),
                order.quantity(),
                id
        ));
    }

    @Override
    public void close() throws Exception {
        if (tradingPort instanceof AutoCloseable closeable) {
            closeable.close();
        }
    }
}
