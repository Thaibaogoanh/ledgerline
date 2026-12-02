package dev.stockexchange.benchmark.vertx;

import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.benchmark.BenchmarkHandler;
import dev.stockexchange.benchmark.BenchmarkOrder;
import io.vertx.core.Vertx;
import io.vertx.ext.web.Router;
import io.vertx.ext.web.handler.BodyHandler;

public final class VertxBenchmarkApplication {
    private VertxBenchmarkApplication() {
    }

    public static void main(String[] args) {
        Vertx vertx = Vertx.vertx();
        ObjectMapper mapper = new ObjectMapper();
        BenchmarkHandler handler = new BenchmarkHandler();
        Router router = Router.router(vertx);
        router.route().handler(BodyHandler.create());
        router.post("/benchmark/orders").handler(context -> {
            try {
                BenchmarkOrder order = mapper.readValue(
                        context.body().buffer().getBytes(),
                        BenchmarkOrder.class
                );
                byte[] response = mapper.writeValueAsBytes(handler.handle(order));
                context.response()
                        .putHeader("content-type", "application/json")
                        .end(io.vertx.core.buffer.Buffer.buffer(response));
            } catch (Exception exception) {
                context.fail(exception);
            }
        });
        vertx.createHttpServer()
                .requestHandler(router)
                .listen(9102)
                .onFailure(Throwable::printStackTrace);
        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            try {
                handler.close();
            } catch (Exception ignored) {
                // JVM is stopping.
            }
            vertx.close();
        }));
    }
}
