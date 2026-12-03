package dev.ledgerline.bus;

/** Any failure talking to the broker. The caller decides whether to retry. */
public class BusException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    public BusException(String message) {
        super(message);
    }

    public BusException(String message, Throwable cause) {
        super(message, cause);
    }
}
