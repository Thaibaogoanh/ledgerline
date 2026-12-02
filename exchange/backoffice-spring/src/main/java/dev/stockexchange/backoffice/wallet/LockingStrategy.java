package dev.stockexchange.backoffice.wallet;

/**
 * Pessimistic locking strategies for database row-level locks.
 *
 * <p>Each strategy maps to a PostgreSQL {@code SELECT ... FOR UPDATE} variant and
 * suits different concurrency scenarios in the trading system.</p>
 *
 * <ul>
 *   <li>{@link #FOR_UPDATE} — blocks until the lock is acquired. Suitable for
 *       low-contention paths where waiting is acceptable.</li>
 *   <li>{@link #FOR_UPDATE_NOWAIT} — fails immediately if the row is already locked.
 *       Preferred for latency-sensitive operations such as funds reservation during
 *       order placement so the caller receives a clear rejection instead of stalling.</li>
 *   <li>{@link #FOR_UPDATE_SKIP_LOCKED} — skips rows that are currently locked.
 *       Ideal for batch processors (e.g., the outbox publisher) where multiple
 *       workers compete for the same table.</li>
 * </ul>
 */
public enum LockingStrategy {

    /** Standard pessimistic lock — blocks until acquired. */
    FOR_UPDATE("FOR UPDATE"),

    /** Fail-fast pessimistic lock — throws if the row is already locked. */
    FOR_UPDATE_NOWAIT("FOR UPDATE NOWAIT"),

    /** Skip-locked pessimistic lock — silently skips locked rows. */
    FOR_UPDATE_SKIP_LOCKED("FOR UPDATE SKIP LOCKED");

    private final String sqlFragment;

    LockingStrategy(String sqlFragment) {
        this.sqlFragment = sqlFragment;
    }

    /**
     * Returns the SQL fragment to append to a {@code SELECT} statement.
     *
     * <p>Example usage:
     * <pre>{@code
     * String sql = "SELECT * FROM wallet_balances WHERE account_id = ? "
     *            + strategy.toSql();
     * }</pre>
     */
    public String toSql() {
        return sqlFragment;
    }
}
