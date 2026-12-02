package dev.stockexchange.transport.aeron;

import io.aeron.ExclusivePublication;
import io.aeron.Publication;
import dev.stockexchange.contracts.TradingCommand;
import org.agrona.concurrent.BackoffIdleStrategy;
import org.agrona.concurrent.IdleStrategy;
import org.agrona.concurrent.UnsafeBuffer;

import java.nio.ByteBuffer;
import java.time.Duration;

public final class AeronCommandPublisher {
    private final ExclusivePublication publication;
    private final UnsafeBuffer buffer = new UnsafeBuffer(
            ByteBuffer.allocateDirect(TradingSbeCodec.MAX_MESSAGE_LENGTH)
    );
    private final IdleStrategy idleStrategy;
    private final long offerTimeoutNanos;

    public AeronCommandPublisher(ExclusivePublication publication) {
        this(
                publication,
                new BackoffIdleStrategy(1, 10, 1, 1_000),
                Duration.ofMillis(10)
        );
    }

    AeronCommandPublisher(
            ExclusivePublication publication,
            IdleStrategy idleStrategy,
            Duration offerTimeout
    ) {
        this.publication = publication;
        this.idleStrategy = idleStrategy;
        this.offerTimeoutNanos = offerTimeout.toNanos();
    }

    public long publish(TradingCommand command) {
        int length = TradingSbeCodec.encode(buffer, 0, command);
        long deadline = System.nanoTime() + offerTimeoutNanos;
        idleStrategy.reset();
        while (true) {
            long result = publication.offer(buffer, 0, length);
            if (result > 0) {
                return result;
            }
            if (result == Publication.CLOSED
                    || result == Publication.MAX_POSITION_EXCEEDED) {
                throw new IllegalStateException(
                        "Aeron publication cannot accept more data: " + result
                );
            }
            if (System.nanoTime() >= deadline) {
                throw new AeronBackPressureException(result);
            }
            idleStrategy.idle();
        }
    }
}
