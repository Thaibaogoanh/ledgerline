package dev.stockexchange.benchmark.quarkus;

import dev.stockexchange.benchmark.BenchmarkHandler;
import dev.stockexchange.benchmark.BenchmarkOrder;
import dev.stockexchange.contracts.OrderResult;
import jakarta.ws.rs.Consumes;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.core.MediaType;

@Path("/benchmark/orders")
@Consumes(MediaType.APPLICATION_JSON)
@Produces(MediaType.APPLICATION_JSON)
public class BenchmarkResource {
    private final BenchmarkHandler handler;

    public BenchmarkResource(BenchmarkHandler handler) {
        this.handler = handler;
    }

    @POST
    public OrderResult place(BenchmarkOrder order) {
        return handler.handle(order);
    }
}
