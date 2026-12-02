package dev.stockexchange.gateway.marketdata;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.contracts.OrderBookSnapshot;
import io.quarkus.runtime.ShutdownEvent;
import io.quarkus.runtime.StartupEvent;
import io.vertx.core.Vertx;
import io.vertx.core.http.HttpServer;
import io.vertx.core.http.ServerWebSocket;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import org.eclipse.microprofile.config.inject.ConfigProperty;

import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

@ApplicationScoped
public class MarketDataHub {
    private final Set<ServerWebSocket> subscribers =
            ConcurrentHashMap.newKeySet();

    @Inject
    Vertx vertx;

    @Inject
    ObjectMapper objectMapper;

    @Inject
    @ConfigProperty(name = "gateway.websocket.enabled")
    boolean enabled;

    @Inject
    @ConfigProperty(name = "gateway.websocket.port")
    int port;

    private volatile HttpServer server;

    void start(@Observes StartupEvent ignored) {
        if (!enabled) {
            return;
        }
        server = vertx.createHttpServer()
                .webSocketHandler(this::handle)
                .listen(port)
                .toCompletionStage()
                .toCompletableFuture()
                .join();
    }

    void stop(@Observes ShutdownEvent ignored) {
        HttpServer current = server;
        if (current != null) {
            current.close();
        }
    }

    public void publish(OrderBookSnapshot snapshot) {
        if (subscribers.isEmpty()) {
            return;
        }
        final String json;
        try {
            json = objectMapper.writeValueAsString(snapshot);
        } catch (JsonProcessingException exception) {
            throw new IllegalStateException("Cannot encode market data", exception);
        }
        subscribers.removeIf(ServerWebSocket::isClosed);
        subscribers.forEach(socket -> socket.writeTextMessage(json));
    }

    private void handle(ServerWebSocket socket) {
        if (!"/ws/market-data".equals(socket.path())) {
            socket.reject();
            return;
        }
        subscribers.add(socket);
        socket.closeHandler(ignored -> subscribers.remove(socket));
        socket.exceptionHandler(ignored -> subscribers.remove(socket));
    }
}
