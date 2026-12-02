package dev.stockexchange.engine;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderBookSnapshot;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingCommand;
import dev.stockexchange.contracts.TradingPort;

import java.util.ArrayList;
import java.util.List;

/**
 * Small reference event log used by deterministic replay tests and the local demo.
 * Aeron Archive is the production replacement.
 */
public final class InMemoryCommandJournal implements TradingPort {
    private final TradingPort delegate;
    private final List<TradingCommand> commands = new ArrayList<>();

    public InMemoryCommandJournal(TradingPort delegate) {
        this.delegate = delegate;
    }

    @Override
    public synchronized OrderResult submit(NewOrderCommand command) {
        commands.add(command);
        return delegate.submit(command);
    }

    @Override
    public synchronized OrderResult cancel(CancelOrderCommand command) {
        commands.add(command);
        return delegate.cancel(command);
    }

    @Override
    public synchronized OrderBookSnapshot orderBook(String symbol, int depth) {
        return delegate.orderBook(symbol, depth);
    }

    public synchronized List<TradingCommand> commands() {
        return List.copyOf(commands);
    }

    public static List<OrderResult> replay(
            List<TradingCommand> commands,
            TradingPort target
    ) {
        List<OrderResult> results = new ArrayList<>(commands.size());
        for (TradingCommand command : commands) {
            if (command instanceof NewOrderCommand newOrder) {
                results.add(target.submit(newOrder));
            } else if (command instanceof CancelOrderCommand cancelOrder) {
                results.add(target.cancel(cancelOrder));
            }
        }
        return results;
    }
}
