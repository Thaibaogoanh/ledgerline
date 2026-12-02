package dev.stockexchange.transport.aeron;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.Side;
import org.agrona.concurrent.UnsafeBuffer;
import org.junit.jupiter.api.Test;

import java.nio.ByteBuffer;

import static org.assertj.core.api.Assertions.assertThat;

class TradingSbeCodecTest {
    private final UnsafeBuffer buffer = new UnsafeBuffer(
            ByteBuffer.allocateDirect(TradingSbeCodec.MAX_MESSAGE_LENGTH)
    );

    @Test
    void roundTripsNewOrder() {
        NewOrderCommand command = new NewOrderCommand(
                7, "client-7", 42, "AAPL", Side.BUY, 10_001, 9, 100
        );

        TradingSbeCodec.encode(buffer, 0, command);
        NewOrderCommand decoded = (NewOrderCommand) TradingSbeCodec.decode(
                buffer, 0, command.receivedAtNanos()
        );

        assertThat(decoded).isEqualTo(command);
    }

    @Test
    void roundTripsCancelOrder() {
        CancelOrderCommand command = new CancelOrderCommand(
                8, "client-7", 42, "AAPL", 101
        );

        TradingSbeCodec.encode(buffer, 0, command);
        CancelOrderCommand decoded = (CancelOrderCommand) TradingSbeCodec.decode(
                buffer, 0, command.receivedAtNanos()
        );

        assertThat(decoded).isEqualTo(command);
    }
}
