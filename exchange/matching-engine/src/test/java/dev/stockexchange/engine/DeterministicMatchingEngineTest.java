package dev.stockexchange.engine;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.OrderStatus;
import dev.stockexchange.contracts.RejectReason;
import dev.stockexchange.contracts.Side;
import org.junit.jupiter.api.Test;

import java.util.List;

import static org.assertj.core.api.Assertions.assertThat;

class DeterministicMatchingEngineTest {
    private final DeterministicMatchingEngine engine =
            new DeterministicMatchingEngine();

    @Test
    void executionIdsStartAfterTheGivenBaseSoARestartedEngineNeverReusesThem() {
        // Two engine lifetimes, the second started later with a larger base:
        // the ledger deduplicates by execution id, so ids must not repeat.
        var first = new DeterministicMatchingEngine(0);
        first.submit(order(1, "s1", 20, Side.SELL, 10_000, 1));
        long firstId = first.submit(order(2, "b1", 10, Side.BUY, 10_000, 1)).executions().get(0).executionId();

        var restarted = new DeterministicMatchingEngine(5_000_000);
        restarted.submit(order(1, "s1", 20, Side.SELL, 10_000, 1));
        long secondId = restarted.submit(order(2, "b1", 10, Side.BUY, 10_000, 1)).executions().get(0).executionId();

        assertThat(firstId).isEqualTo(1);
        assertThat(secondId).isEqualTo(5_000_001);
    }

    @Test
    void matchesAtRestingPriceAndLeavesPartialIncomingQuantity() {
        var sell = engine.submit(order(1, "sell-1", 20, Side.SELL, 10_000, 4));
        var buy = engine.submit(order(2, "buy-1", 10, Side.BUY, 10_100, 10));

        assertThat(sell.status()).isEqualTo(OrderStatus.ACCEPTED);
        assertThat(buy.status()).isEqualTo(OrderStatus.PARTIALLY_FILLED);
        assertThat(buy.filledQuantity()).isEqualTo(4);
        assertThat(buy.remainingQuantity()).isEqualTo(6);
        assertThat(buy.executions()).singleElement().satisfies(execution -> {
            assertThat(execution.price()).isEqualTo(10_000);
            assertThat(execution.quantity()).isEqualTo(4);
        });
        assertThat(engine.orderBook("AAPL", 10).bids())
                .singleElement()
                .satisfies(level -> {
                    assertThat(level.price()).isEqualTo(10_100);
                    assertThat(level.quantity()).isEqualTo(6);
                });
    }

    @Test
    void preservesFifoWithinPriceLevel() {
        var first = engine.submit(order(1, "sell-first", 20, Side.SELL, 10_000, 2));
        var second = engine.submit(order(2, "sell-second", 21, Side.SELL, 10_000, 2));

        var result = engine.submit(order(3, "buy", 10, Side.BUY, 10_000, 3));

        assertThat(result.executions()).hasSize(2);
        assertThat(result.executions().get(0).sellOrderId()).isEqualTo(first.orderId());
        assertThat(result.executions().get(1).sellOrderId()).isEqualTo(second.orderId());
        assertThat(engine.orderBook("AAPL", 10).asks())
                .singleElement()
                .extracting(level -> level.quantity())
                .isEqualTo(1L);
    }

    @Test
    void cancelRemovesOrderInConstantLookupTime() {
        engine.submit(order(1, "buy-1", 10, Side.BUY, 9_900, 5));

        var result = engine.cancel(new CancelOrderCommand(
                2,
                "buy-1",
                10,
                "AAPL",
                2
        ));

        assertThat(result.status()).isEqualTo(OrderStatus.CANCELED);
        assertThat(result.remainingQuantity()).isEqualTo(5);
        assertThat(engine.orderBook("AAPL", 10).bids()).isEmpty();
    }

    @Test
    void neverReusesClientOrderIdEvenAfterFill() {
        engine.submit(order(1, "sell", 20, Side.SELL, 10_000, 1));
        engine.submit(order(2, "buy", 10, Side.BUY, 10_000, 1));

        var duplicate = engine.submit(order(3, "buy", 10, Side.BUY, 9_000, 1));

        assertThat(duplicate.rejectReason())
                .isEqualTo(RejectReason.DUPLICATE_CLIENT_ORDER_ID);
    }

    @Test
    void replayProducesIdenticalResultsAndBook() {
        InMemoryCommandJournal journal =
                new InMemoryCommandJournal(new DeterministicMatchingEngine());
        List<OrderResult> original = List.of(
                journal.submit(order(1, "s1", 20, Side.SELL, 10_000, 4)),
                journal.submit(order(2, "s2", 21, Side.SELL, 10_100, 5)),
                journal.submit(order(3, "b1", 10, Side.BUY, 10_100, 6)),
                journal.cancel(new CancelOrderCommand(4, "s2", 21, "AAPL", 4))
        );

        DeterministicMatchingEngine replayed = new DeterministicMatchingEngine();
        var replayResults = InMemoryCommandJournal.replay(
                journal.commands(),
                replayed
        );

        assertThat(replayResults).containsExactlyElementsOf(original);
        assertThat(replayed.orderBook("AAPL", 10))
                .isEqualTo(journal.orderBook("AAPL", 10));
    }

    private static NewOrderCommand order(
            long commandId,
            String clientOrderId,
            long accountId,
            Side side,
            long price,
            long quantity
    ) {
        return new NewOrderCommand(
                commandId,
                clientOrderId,
                accountId,
                "AAPL",
                side,
                price,
                quantity,
                commandId
        );
    }
}
