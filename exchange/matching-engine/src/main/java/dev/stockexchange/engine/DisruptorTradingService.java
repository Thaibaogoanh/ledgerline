package dev.stockexchange.engine;

import com.lmax.disruptor.BlockingWaitStrategy;
import com.lmax.disruptor.EventHandler;
import com.lmax.disruptor.RingBuffer;
import com.lmax.disruptor.dsl.Disruptor;
import com.lmax.disruptor.dsl.ProducerType;
import com.lmax.disruptor.util.DaemonThreadFactory;
import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderBookSnapshot;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingPort;

import java.time.Duration;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/**
 * Serializes concurrent gateway calls onto a single matching-engine writer.
 *
 * <p>The request future is an edge allocation. The matching algorithm itself remains
 * single-writer and lock free. A remote Aeron adapter can replace this class without
 * changing gateway resources.</p>
 */
public final class DisruptorTradingService implements TradingPort, AutoCloseable {
    private static final int DEFAULT_RING_SIZE = 65_536;

    private final Disruptor<EngineRequest> disruptor;
    private final RingBuffer<EngineRequest> ringBuffer;
    private final Duration timeout;

    public DisruptorTradingService() {
        this(new DeterministicMatchingEngine(), Duration.ofSeconds(2));
    }

    public DisruptorTradingService(
            DeterministicMatchingEngine engine,
            Duration timeout
    ) {
        this.timeout = Objects.requireNonNull(timeout, "timeout");
        this.disruptor = new Disruptor<>(
                EngineRequest::new,
                DEFAULT_RING_SIZE,
                DaemonThreadFactory.INSTANCE,
                ProducerType.MULTI,
                new BlockingWaitStrategy()
        );
        this.disruptor.handleEventsWith(new RequestHandler(engine));
        this.ringBuffer = disruptor.start();
    }

    @Override
    public OrderResult submit(NewOrderCommand command) {
        return request(RequestType.SUBMIT, command, null, 0, OrderResult.class);
    }

    @Override
    public OrderResult cancel(CancelOrderCommand command) {
        return request(RequestType.CANCEL, command, null, 0, OrderResult.class);
    }

    @Override
    public OrderBookSnapshot orderBook(String symbol, int depth) {
        return request(RequestType.SNAPSHOT, null, symbol, depth, OrderBookSnapshot.class);
    }

    private <T> T request(
            RequestType type,
            Object command,
            String symbol,
            int depth,
            Class<T> resultType
    ) {
        CompletableFuture<Object> result = new CompletableFuture<>();
        long sequence = ringBuffer.next();
        try {
            EngineRequest request = ringBuffer.get(sequence);
            request.type = type;
            request.command = command;
            request.symbol = symbol;
            request.depth = depth;
            request.result = result;
        } finally {
            ringBuffer.publish(sequence);
        }
        try {
            return resultType.cast(
                    result.get(timeout.toMillis(), TimeUnit.MILLISECONDS)
            );
        } catch (Exception exception) {
            throw new TradingServiceException(
                    "Trading request did not complete",
                    exception
            );
        }
    }

    @Override
    public void close() {
        disruptor.shutdown();
    }

    private enum RequestType {
        SUBMIT,
        CANCEL,
        SNAPSHOT
    }

    private static final class EngineRequest {
        RequestType type;
        Object command;
        String symbol;
        int depth;
        CompletableFuture<Object> result;

        void clear() {
            type = null;
            command = null;
            symbol = null;
            depth = 0;
            result = null;
        }
    }

    private static final class RequestHandler
            implements EventHandler<EngineRequest> {
        private final DeterministicMatchingEngine engine;

        private RequestHandler(DeterministicMatchingEngine engine) {
            this.engine = engine;
        }

        @Override
        public void onEvent(
                EngineRequest request,
                long sequence,
                boolean endOfBatch
        ) {
            try {
                Object response = switch (request.type) {
                    case SUBMIT -> engine.submit(
                            (NewOrderCommand) request.command
                    );
                    case CANCEL -> engine.cancel(
                            (CancelOrderCommand) request.command
                    );
                    case SNAPSHOT -> engine.orderBook(
                            request.symbol,
                            request.depth
                    );
                };
                request.result.complete(response);
            } catch (Throwable throwable) {
                request.result.completeExceptionally(throwable);
            } finally {
                request.clear();
            }
        }
    }
}
