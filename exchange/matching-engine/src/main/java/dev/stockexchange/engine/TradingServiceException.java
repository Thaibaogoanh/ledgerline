package dev.stockexchange.engine;

public final class TradingServiceException extends RuntimeException {
    public TradingServiceException(String message, Throwable cause) {
        super(message, cause);
    }
}
