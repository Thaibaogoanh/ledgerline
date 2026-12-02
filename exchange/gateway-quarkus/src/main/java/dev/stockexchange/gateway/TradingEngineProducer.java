package dev.stockexchange.gateway;

import dev.stockexchange.contracts.TradingPort;
import dev.stockexchange.engine.DisruptorTradingService;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.inject.Disposes;
import jakarta.enterprise.inject.Produces;
import jakarta.inject.Singleton;

@ApplicationScoped
public class TradingEngineProducer {
    @Produces
    @Singleton
    TradingPort tradingPort() {
        return new DisruptorTradingService();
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
