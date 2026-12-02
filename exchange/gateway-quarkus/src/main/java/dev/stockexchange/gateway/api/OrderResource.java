package dev.stockexchange.gateway.api;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.Execution;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderBookSnapshot;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingPort;
import dev.stockexchange.gateway.edge.AccountRateLimiter;
import dev.stockexchange.gateway.marketdata.MarketDataHub;
import dev.stockexchange.gateway.outbound.AsyncResultPublisher;
import dev.stockexchange.gateway.pretrade.PreTradeRejectedException;
import dev.stockexchange.gateway.pretrade.PreTradeService;
import io.micrometer.core.instrument.Counter;
import io.micrometer.core.instrument.MeterRegistry;
import jakarta.validation.Valid;
import jakarta.ws.rs.Consumes;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.NotFoundException;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.QueryParam;
import jakarta.ws.rs.WebApplicationException;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;

import java.util.List;
import java.util.concurrent.atomic.AtomicLong;

@Path("/api/v1")
@Consumes(MediaType.APPLICATION_JSON)
@Produces(MediaType.APPLICATION_JSON)
public class OrderResource {
    private final TradingPort tradingPort;
    private final OrderQueryStore queryStore;
    private final AccountRateLimiter rateLimiter;
    private final MarketDataHub marketDataHub;
    private final AsyncResultPublisher resultPublisher;
    private final PreTradeService preTradeService;
    private final AtomicLong commandIds = new AtomicLong();
    private final Counter acceptedOrders;
    private final Counter rejectedOrders;
    private final Counter preTradeRejections;

    public OrderResource(
            TradingPort tradingPort,
            OrderQueryStore queryStore,
            AccountRateLimiter rateLimiter,
            MarketDataHub marketDataHub,
            AsyncResultPublisher resultPublisher,
            PreTradeService preTradeService,
            MeterRegistry meterRegistry
    ) {
        this.tradingPort = tradingPort;
        this.queryStore = queryStore;
        this.rateLimiter = rateLimiter;
        this.marketDataHub = marketDataHub;
        this.resultPublisher = resultPublisher;
        this.preTradeService = preTradeService;
        this.acceptedOrders = meterRegistry.counter("exchange.orders.accepted");
        this.rejectedOrders = meterRegistry.counter("exchange.orders.rejected");
        this.preTradeRejections = meterRegistry.counter("exchange.orders.pretrade_rejected");
    }

    /**
     * Places a new limit order.
     *
     * <h3>Flow</h3>
     * <ol>
     *   <li>Rate limit check</li>
     *   <li>Pre-trade: risk reserve + funds/position reservation (via backoffice)</li>
     *   <li>Submit to matching engine (via Disruptor single-writer)</li>
     *   <li>If engine rejects → compensate pre-trade reservations</li>
     *   <li>Record result + publish to WebSocket/Kafka</li>
     * </ol>
     */
    @POST
    @Path("/orders")
    public Response place(@Valid NewOrderRequest request) {
        enforceRateLimit(request.accountId());

        NewOrderCommand command = new NewOrderCommand(
                commandIds.incrementAndGet(),
                request.clientOrderId(),
                request.accountId(),
                request.symbol(),
                request.side(),
                request.price(),
                request.quantity(),
                System.nanoTime()
        );

        // Pre-trade validation: risk check + funds/position reservation
        try {
            preTradeService.checkAndReserve(command);
        } catch (PreTradeRejectedException exception) {
            preTradeRejections.increment();
            return Response.status(422)
                    .entity(new PreTradeError(
                            "pre_trade_rejected",
                            exception.getMessage(),
                            exception.clientOrderId()
                    ))
                    .build();
        }

        // Submit to matching engine
        OrderResult result = tradingPort.submit(command);

        // Compensate pre-trade reservations if the engine rejected the order
        if (!result.accepted()) {
            preTradeService.compensate(command);
        }

        recordAndPublish(request.symbol(), result);
        return Response.status(result.accepted() ? 202 : 422)
                .entity(result)
                .build();
    }

    @POST
    @Path("/orders/{clientOrderId}/cancel")
    public Response cancel(
            @PathParam("clientOrderId") String clientOrderId,
            @Valid CancelOrderRequest request
    ) {
        enforceRateLimit(request.accountId());
        OrderResult result = tradingPort.cancel(new CancelOrderCommand(
                commandIds.incrementAndGet(),
                clientOrderId,
                request.accountId(),
                request.symbol(),
                System.nanoTime()
        ));

        // On successful cancel, release pre-trade reservations
        if (result.accepted() && result.remainingQuantity() > 0) {
            try {
                // Release risk for remaining quantity
                // Release funds for remaining value (BUY orders)
                NewOrderCommand compensationRef = new NewOrderCommand(
                        0, clientOrderId, request.accountId(), request.symbol(),
                        result.side(), result.price(), result.remainingQuantity(), 0
                );
                preTradeService.compensate(compensationRef);
            } catch (Exception exception) {
                // Log but don't fail the cancel response — compensation is best-effort
                // Settlement reconciliation will catch any discrepancies
            }
        }

        recordAndPublish(request.symbol(), result);
        return Response.status(result.accepted() ? 202 : 404)
                .entity(result)
                .build();
    }

    @GET
    @Path("/orders/{clientOrderId}")
    public OrderResult order(@PathParam("clientOrderId") String clientOrderId) {
        OrderResult result = queryStore.order(clientOrderId);
        if (result == null) {
            throw new NotFoundException();
        }
        return result;
    }

    @GET
    @Path("/executions")
    public List<Execution> executions() {
        return queryStore.executions();
    }

    @GET
    @Path("/market-data/books/{symbol}")
    public OrderBookSnapshot book(
            @PathParam("symbol") String symbol,
            @QueryParam("depth") Integer depth
    ) {
        return tradingPort.orderBook(symbol, depth == null ? 10 : depth);
    }

    private void enforceRateLimit(long accountId) {
        if (!rateLimiter.allow(accountId)) {
            throw new WebApplicationException(
                    Response.status(429)
                            .entity(new RateLimitError("rate_limit_exceeded"))
                            .build()
            );
        }
    }

    private void recordAndPublish(String symbol, OrderResult result) {
        queryStore.record(result);
        resultPublisher.publish(result);
        if (result.accepted()) {
            acceptedOrders.increment();
        } else {
            rejectedOrders.increment();
        }
        marketDataHub.publish(tradingPort.orderBook(symbol, 10));
    }

    public record RateLimitError(String error) {
    }

    public record PreTradeError(String error, String message, String clientOrderId) {
    }
}
