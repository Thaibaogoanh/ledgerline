package dev.stockexchange.transport.aeron;

import io.aeron.Subscription;
import io.aeron.logbuffer.Header;
import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingCommand;
import dev.stockexchange.contracts.TradingPort;
import org.agrona.DirectBuffer;
import org.agrona.concurrent.Agent;

import java.util.Objects;
import java.util.function.Consumer;

/**
 * Aeron subscription agent. Run it with Agrona AgentRunner on a pinned core.
 */
public final class AeronEngineAgent implements Agent {
    private final Subscription subscription;
    private final TradingPort tradingPort;
    private final Consumer<OrderResult> resultSink;
    private final int fragmentLimit;

    public AeronEngineAgent(
            Subscription subscription,
            TradingPort tradingPort,
            Consumer<OrderResult> resultSink,
            int fragmentLimit
    ) {
        this.subscription = Objects.requireNonNull(subscription);
        this.tradingPort = Objects.requireNonNull(tradingPort);
        this.resultSink = Objects.requireNonNull(resultSink);
        this.fragmentLimit = fragmentLimit;
    }

    @Override
    public int doWork() {
        return subscription.poll(this::onFragment, fragmentLimit);
    }

    @Override
    public String roleName() {
        return "aeron-matching-engine";
    }

    private void onFragment(
            DirectBuffer buffer,
            int offset,
            int length,
            Header header
    ) {
        TradingCommand command = TradingSbeCodec.decode(
                buffer,
                offset,
                System.nanoTime()
        );
        OrderResult result = command instanceof NewOrderCommand newOrder
                ? tradingPort.submit(newOrder)
                : tradingPort.cancel((CancelOrderCommand) command);
        resultSink.accept(result);
    }
}
