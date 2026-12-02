package dev.stockexchange.contracts;

public interface TradingPort {
    OrderResult submit(NewOrderCommand command);

    OrderResult cancel(CancelOrderCommand command);

    OrderBookSnapshot orderBook(String symbol, int depth);
}
