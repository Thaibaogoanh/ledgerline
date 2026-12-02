package dev.stockexchange.backoffice.wallet;

/**
 * Thrown when a {@link LockingStrategy#FOR_UPDATE_NOWAIT} lock acquisition fails
 * because the target row is already locked by another transaction.
 *
 * <p>This maps to HTTP 409 Conflict at the controller layer, giving the client
 * a clear signal to retry the operation after a short back-off.</p>
 */
public class PessimisticLockFailedException extends RuntimeException {
    private final long accountId;
    private final String resource;

    public PessimisticLockFailedException(long accountId, String resource) {
        super("Cannot acquire lock on %s for account %d — row is locked by another transaction"
                .formatted(resource, accountId));
        this.accountId = accountId;
        this.resource = resource;
    }

    public PessimisticLockFailedException(long accountId, String resource, Throwable cause) {
        super("Cannot acquire lock on %s for account %d — row is locked by another transaction"
                .formatted(resource, accountId), cause);
        this.accountId = accountId;
        this.resource = resource;
    }

    public long accountId() {
        return accountId;
    }

    public String resource() {
        return resource;
    }
}
