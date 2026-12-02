package dev.stockexchange.gateway.edge;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.TradingCommand;
import dev.stockexchange.contracts.TradingPort;
import dev.stockexchange.transport.aeron.TradingSbeCodec;
import io.quarkus.runtime.ShutdownEvent;
import io.quarkus.runtime.StartupEvent;
import io.vertx.core.Vertx;
import io.vertx.core.buffer.Buffer;
import io.vertx.core.net.NetServer;
import io.vertx.core.net.NetSocket;
import io.vertx.core.parsetools.RecordParser;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import org.agrona.concurrent.UnsafeBuffer;
import org.eclipse.microprofile.config.inject.ConfigProperty;

/**
 * Length-prefixed SBE/TCP adapter for colocated or institutional clients.
 *
 * <p>Frame format: four-byte network-order length followed by one message matching
 * trading-messages.xml. Responses are length-prefixed JSON in the MVP; a production
 * deployment should use a generated SBE OrderResult schema.</p>
 */
@ApplicationScoped
public class BinaryTcpGateway {
    private static final int MAX_FRAME_LENGTH = 4 * 1024;

    @Inject
    Vertx vertx;

    @Inject
    TradingPort tradingPort;

    @Inject
    ObjectMapper objectMapper;

    @Inject
    @ConfigProperty(name = "gateway.binary-tcp.enabled")
    boolean enabled;

    @Inject
    @ConfigProperty(name = "gateway.binary-tcp.port")
    int port;

    private volatile NetServer server;

    void start(@Observes StartupEvent ignored) {
        if (!enabled) {
            return;
        }
        server = vertx.createNetServer()
                .connectHandler(this::connected)
                .listen(port)
                .toCompletionStage()
                .toCompletableFuture()
                .join();
    }

    void stop(@Observes ShutdownEvent ignored) {
        NetServer current = server;
        if (current != null) {
            current.close();
        }
    }

    private void connected(NetSocket socket) {
        RecordParser parser = RecordParser.newFixed(4);
        parser.setOutput(buffer -> readLength(socket, parser, buffer));
        socket.handler(parser);
    }

    private void readLength(
            NetSocket socket,
            RecordParser parser,
            Buffer header
    ) {
        int length = header.getInt(0);
        if (length < TradingSbeCodec.HEADER_LENGTH || length > MAX_FRAME_LENGTH) {
            socket.close();
            return;
        }
        parser.fixedSizeMode(length);
        parser.setOutput(payload -> {
            handleFrame(socket, payload);
            parser.fixedSizeMode(4);
            parser.setOutput(next -> readLength(socket, parser, next));
        });
    }

    private void handleFrame(NetSocket socket, Buffer payload) {
        try {
            TradingCommand command = TradingSbeCodec.decode(
                    new UnsafeBuffer(payload.getBytes()),
                    0,
                    System.nanoTime()
            );
            OrderResult result = command instanceof NewOrderCommand newOrder
                    ? tradingPort.submit(newOrder)
                    : tradingPort.cancel((CancelOrderCommand) command);
            byte[] json = objectMapper.writeValueAsBytes(result);
            socket.write(Buffer.buffer(4 + json.length)
                    .appendInt(json.length)
                    .appendBytes(json));
        } catch (JsonProcessingException exception) {
            socket.close();
        } catch (RuntimeException exception) {
            socket.close();
        }
    }
}
