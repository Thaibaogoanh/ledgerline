package dev.stockexchange.backoffice.settlement;

import dev.stockexchange.backoffice.wallet.PessimisticLockFailedException;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.dao.CannotAcquireLockException;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;

/**
 * Manages share positions per account. Uses pessimistic locking for
 * safe concurrent position updates during settlement and pre-trade checks.
 */
@Service
public class PositionService {
    private static final Logger log = LoggerFactory.getLogger(PositionService.class);

    private final JdbcTemplate jdbcTemplate;

    public PositionService(JdbcTemplate jdbcTemplate) {
        this.jdbcTemplate = jdbcTemplate;
    }

    /**
     * Reserves a position for a SELL order — ensures the account holds enough shares.
     * Uses {@code FOR UPDATE NOWAIT} for fail-fast behavior during pre-trade.
     *
     * @throws InsufficientPositionException if the account doesn't hold enough shares
     * @throws PessimisticLockFailedException if the position row is locked
     */
    @Transactional
    public long reservePosition(long accountId, String symbol, long quantity) {
        if (quantity <= 0) {
            throw new IllegalArgumentException("quantity must be positive");
        }

        Long currentQuantity;
        try {
            currentQuantity = jdbcTemplate.queryForObject("""
                    SELECT quantity FROM positions
                    WHERE account_id = ? AND symbol = ?
                    FOR UPDATE NOWAIT
                    """, Long.class, accountId, symbol);
        } catch (CannotAcquireLockException exception) {
            throw new PessimisticLockFailedException(
                    accountId,
                    "position(%d/%s)".formatted(accountId, symbol),
                    exception
            );
        }

        if (currentQuantity == null || currentQuantity < quantity) {
            throw new InsufficientPositionException(
                    accountId, symbol, quantity,
                    currentQuantity == null ? 0 : currentQuantity
            );
        }

        log.debug("Position check passed: account={} symbol={} requested={} held={}",
                accountId, symbol, quantity, currentQuantity);
        return currentQuantity;
    }

    /**
     * Reads the current position for an account+symbol (non-locking, for queries).
     */
    @Transactional(readOnly = true)
    public long currentPosition(long accountId, String symbol) {
        Long quantity = jdbcTemplate.queryForObject("""
                SELECT quantity FROM positions
                WHERE account_id = ? AND symbol = ?
                """, Long.class, accountId, symbol);
        return quantity == null ? 0 : quantity;
    }

    /**
     * Thrown when a SELL order exceeds the available share position.
     */
    public static class InsufficientPositionException extends RuntimeException {
        private final long accountId;
        private final String symbol;
        private final long requested;
        private final long available;

        public InsufficientPositionException(
                long accountId, String symbol, long requested, long available
        ) {
            super("Insufficient position for account %d symbol %s: requested=%d available=%d"
                    .formatted(accountId, symbol, requested, available));
            this.accountId = accountId;
            this.symbol = symbol;
            this.requested = requested;
            this.available = available;
        }

        public long accountId() { return accountId; }
        public String symbol() { return symbol; }
        public long requested() { return requested; }
        public long available() { return available; }
    }
}
