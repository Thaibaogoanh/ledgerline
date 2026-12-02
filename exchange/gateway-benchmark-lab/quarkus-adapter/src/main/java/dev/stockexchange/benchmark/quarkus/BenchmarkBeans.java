package dev.stockexchange.benchmark.quarkus;

import dev.stockexchange.benchmark.BenchmarkHandler;
import jakarta.enterprise.inject.Disposes;
import jakarta.enterprise.inject.Produces;
import jakarta.inject.Singleton;

public class BenchmarkBeans {
    @Produces
    @Singleton
    BenchmarkHandler handler() {
        return new BenchmarkHandler();
    }

    void close(@Disposes BenchmarkHandler handler) throws Exception {
        handler.close();
    }
}
