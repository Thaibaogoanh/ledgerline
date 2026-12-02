package dev.stockexchange.gateway.edge;

import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.eclipse.microprofile.config.inject.ConfigProperty;

import java.util.concurrent.ConcurrentHashMap;

@ApplicationScoped
public class AccountRateLimiter {
    private final ConcurrentHashMap<Long, Window> windows =
            new ConcurrentHashMap<>();
    private final int limit;

    @Inject
    public AccountRateLimiter(
            @ConfigProperty(name = "gateway.rate-limit.orders-per-second")
            int limit
    ) {
        this.limit = limit;
    }

    public boolean allow(long accountId) {
        long second = System.currentTimeMillis() / 1_000;
        Window window = windows.computeIfAbsent(
                accountId,
                ignored -> new Window(second)
        );
        synchronized (window) {
            if (window.second != second) {
                window.second = second;
                window.count = 0;
            }
            return ++window.count <= limit;
        }
    }

    private static final class Window {
        private long second;
        private int count;

        private Window(long second) {
            this.second = second;
        }
    }
}
