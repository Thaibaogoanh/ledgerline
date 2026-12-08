package dev.stockexchange.engine;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.Execution;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderBookSnapshot;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.OrderStatus;
import dev.stockexchange.contracts.RejectReason;
import dev.stockexchange.contracts.Side;
import dev.stockexchange.contracts.TradingPort;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.NavigableMap;
import java.util.Set;

/**
 * Framework-free deterministic matching core.
 *
 * <p>The class is intentionally not thread safe. Every mutation must be invoked by
 * one sequencer thread. {@link DisruptorTradingService} is the production-facing
 * adapter that enforces this ownership rule.</p>
 */
public final class DeterministicMatchingEngine implements TradingPort {
    private final Map<String, SymbolOrderBook> books = new HashMap<>();
    private final Set<String> knownClientOrderIds = new HashSet<>();
    private long nextSequence = 1;
    private long nextOrderId = 1;
    private long nextExecutionId;

    /** Execution ids start at 1: deterministic, for tests and journal replay. */
    public DeterministicMatchingEngine() {
        this(0);
    }

    /**
     * Execution ids start at {@code executionIdBase + 1}.
     *
     * <p>Downstream consumers deduplicate by execution id (the ledger's
     * idempotency key is {@code exec:<id>}). This engine keeps its state in
     * memory, so a process that restarted at 1 would emit ids that the ledger
     * has already seen and every new trade would be dropped as a duplicate.
     * A running instance therefore takes a base that is larger than any id an
     * earlier instance could have issued. The base is part of the engine's
     * state: a journal replay must use the same one.</p>
     */
    public DeterministicMatchingEngine(long executionIdBase) {
        if (executionIdBase < 0) {
            throw new IllegalArgumentException("executionIdBase must be >= 0");
        }
        this.nextExecutionId = executionIdBase + 1;
    }

    @Override
    public OrderResult submit(NewOrderCommand command) {
        long sequence = nextSequence++;
        RejectReason validation = validate(command);
        if (validation != RejectReason.NONE) {
            return rejected(sequence, command, validation);
        }

        String lookupKey = EngineOrder.lookupKey(
                command.accountId(),
                command.clientOrderId()
        );
        if (!knownClientOrderIds.add(lookupKey)) {
            return rejected(
                    sequence,
                    command,
                    RejectReason.DUPLICATE_CLIENT_ORDER_ID
            );
        }

        SymbolOrderBook book = books.computeIfAbsent(
                command.symbol(),
                ignored -> new SymbolOrderBook()
        );
        EngineOrder incoming = new EngineOrder(
                nextOrderId++,
                command.clientOrderId(),
                command.accountId(),
                command.symbol(),
                command.side(),
                command.price(),
                command.quantity(),
                sequence
        );
        List<Execution> executions = match(book, incoming);

        if (incoming.remainingQuantity > 0) {
            incoming.status = incoming.filledQuantity() == 0
                    ? OrderStatus.ACCEPTED
                    : OrderStatus.PARTIALLY_FILLED;
            book.rest(incoming);
        } else {
            incoming.status = OrderStatus.FILLED;
        }

        return result(sequence, incoming, executions);
    }

    @Override
    public OrderResult cancel(CancelOrderCommand command) {
        long sequence = nextSequence++;
        SymbolOrderBook book = books.get(command.symbol());
        EngineOrder order = book == null
                ? null
                : book.find(command.accountId(), command.clientOrderId());
        if (order == null) {
            return rejected(sequence, command, RejectReason.UNKNOWN_ORDER);
        }

        book.remove(order);
        order.status = OrderStatus.CANCELED;
        return result(sequence, order, List.of());
    }

    @Override
    public OrderBookSnapshot orderBook(String symbol, int depth) {
        if (depth < 1 || depth > 100) {
            throw new IllegalArgumentException("depth must be between 1 and 100");
        }
        SymbolOrderBook book = books.get(symbol);
        if (book == null) {
            return new OrderBookSnapshot(
                    symbol,
                    lastSequence(),
                    List.of(),
                    List.of()
            );
        }
        return new OrderBookSnapshot(
                symbol,
                lastSequence(),
                book.bids(depth),
                book.asks(depth)
        );
    }

    public long lastSequence() {
        return nextSequence - 1;
    }

    private List<Execution> match(SymbolOrderBook book, EngineOrder incoming) {
        List<Execution> executions = new ArrayList<>();
        NavigableMap<Long, PriceLevel> opposite = book.opposite(incoming.side);

        while (incoming.remainingQuantity > 0 && !opposite.isEmpty()) {
            PriceLevel best = opposite.firstEntry().getValue();
            if (!crosses(incoming.side, incoming.price, best.price)) {
                break;
            }

            EngineOrder resting = best.head;
            while (resting != null && incoming.remainingQuantity > 0) {
                EngineOrder next = resting.next;
                long matched = Math.min(
                        incoming.remainingQuantity,
                        resting.remainingQuantity
                );
                incoming.remainingQuantity -= matched;
                resting.remainingQuantity -= matched;
                best.execute(matched);

                long buyOrderId = incoming.side == Side.BUY
                        ? incoming.orderId : resting.orderId;
                long sellOrderId = incoming.side == Side.SELL
                        ? incoming.orderId : resting.orderId;
                long buyAccountId = incoming.side == Side.BUY
                        ? incoming.accountId : resting.accountId;
                long sellAccountId = incoming.side == Side.SELL
                        ? incoming.accountId : resting.accountId;
                executions.add(new Execution(
                        nextExecutionId++,
                        nextSequence++,
                        buyOrderId,
                        sellOrderId,
                        buyAccountId,
                        sellAccountId,
                        incoming.symbol,
                        resting.price,
                        matched
                ));

                if (resting.remainingQuantity == 0) {
                    resting.status = OrderStatus.FILLED;
                    book.removeFilled(resting);
                } else {
                    resting.status = OrderStatus.PARTIALLY_FILLED;
                }
                resting = next;
            }
        }
        return executions;
    }

    private static boolean crosses(Side side, long limitPrice, long bestPrice) {
        return side == Side.BUY
                ? limitPrice >= bestPrice
                : limitPrice <= bestPrice;
    }

    private static RejectReason validate(NewOrderCommand command) {
        if (command.symbol().isBlank() || command.symbol().length() > 12) {
            return RejectReason.INVALID_SYMBOL;
        }
        if (command.price() <= 0) {
            return RejectReason.INVALID_PRICE;
        }
        if (command.quantity() <= 0) {
            return RejectReason.INVALID_QUANTITY;
        }
        return RejectReason.NONE;
    }

    private static OrderResult result(
            long sequence,
            EngineOrder order,
            List<Execution> executions
    ) {
        return new OrderResult(
                sequence,
                order.orderId,
                order.clientOrderId,
                order.accountId,
                order.symbol,
                order.side,
                order.price,
                order.status,
                RejectReason.NONE,
                order.quantity,
                order.filledQuantity(),
                order.remainingQuantity,
                executions
        );
    }

    private static OrderResult rejected(
            long sequence,
            NewOrderCommand command,
            RejectReason reason
    ) {
        return new OrderResult(
                sequence,
                0,
                command.clientOrderId(),
                command.accountId(),
                command.symbol(),
                command.side(),
                command.price(),
                OrderStatus.REJECTED,
                reason,
                command.quantity(),
                0,
                command.quantity(),
                List.of()
        );
    }

    private static OrderResult rejected(
            long sequence,
            CancelOrderCommand command,
            RejectReason reason
    ) {
        return new OrderResult(
                sequence,
                0,
                command.clientOrderId(),
                command.accountId(),
                command.symbol(),
                null,
                0,
                OrderStatus.REJECTED,
                reason,
                0,
                0,
                0,
                List.of()
        );
    }
}
