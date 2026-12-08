package dev.stockexchange.gateway;

import dev.stockexchange.contracts.TradingPort;
import dev.stockexchange.engine.DeterministicMatchingEngine;
import dev.stockexchange.engine.DisruptorTradingService;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.inject.Disposes;
import jakarta.enterprise.inject.Produces;
import jakarta.inject.Singleton;

import java.time.Duration;

@ApplicationScoped
public class TradingEngineProducer {
    @Produces
    @Singleton
    TradingPort tradingPort() {
        return new DisruptorTradingService(
                new DeterministicMatchingEngine(executionIdBase(System.currentTimeMillis())),
                Duration.ofSeconds(2));
    }

    /**
     * Startup time in ms x 1,000,000: an instance started at least 1 ms after
     * another one never reuses its execution ids unless that one issued more
     * than 1,000,000 executions per millisecond of difference (1e9 per second).
     * Max ~9.2e18 / 1e6 ms = year 2262. Replace with the journal's last id once
     * the engine has a durable journal.
     */
    static long executionIdBase(long startupMillis) {
        return Math.multiplyExact(startupMillis, 1_000_000L);
    }

    void close(@Disposes TradingPort tradingPort) {
        if (tradingPort instanceof AutoCloseable closeable) {
            try {
                closeable.close();
            } catch (Exception exception) {
                throw new IllegalStateException("Unable to stop trading engine", exception);
            }
        }
    }
}
