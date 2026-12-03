package dev.ledgerline.ledger;

/** A ledger operation failed for good (not retryable, or retries exhausted). */
public class LedgerException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    public LedgerException(String message, Throwable cause) {
        super(message, cause);
    }
}
