package dev.stockexchange.backoffice.risk;

import dev.stockexchange.backoffice.wallet.PessimisticLockFailedException;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.dao.CannotAcquireLockException;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;

import java.time.Clock;
import java.time.LocalDate;

/**
 * Pre-trade and intra-day risk management using pessimistic locking.
 *
 * <p>Uses {@code SELECT ... FOR UPDATE NOWAIT} to fail fast when concurrent
 * risk checks target the same account+symbol+day row.</p>
 */
@Service
public class RiskService {
    private static final Logger log = LoggerFactory.getLogger(RiskService.class);

    private final JdbcTemplate jdbcTemplate;
    private final Clock clock;
    private final long dailyShareLimit;

    public RiskService(
            JdbcTemplate jdbcTemplate,
            @Value("${exchange.risk.daily-share-limit:1000000}") long dailyShareLimit
    ) {
        this(jdbcTemplate, Clock.systemUTC(), dailyShareLimit);
    }

    RiskService(JdbcTemplate jdbcTemplate, Clock clock, long dailyShareLimit) {
        this.jdbcTemplate = jdbcTemplate;
        this.clock = clock;
        this.dailyShareLimit = dailyShareLimit;
    }

    /**
     * Reserves daily quantity for an order. Fails fast with NOWAIT if the row
     * is already locked by another concurrent reserve.
     *
     * @return the updated cumulative daily quantity after reservation
     * @throws RiskLimitExceededException    if the reservation would exceed the daily limit
     * @throws PessimisticLockFailedException if the risk row is locked by another transaction
     */
    @Transactional
    public long reserveDailyQuantity(
            long accountId,
            String symbol,
            long quantity
    ) {
        if (quantity <= 0) {
            throw new IllegalArgumentException("quantity must be positive");
        }
        LocalDate tradingDay = LocalDate.now(clock);

        // Upsert the risk row if it doesn't exist for today
        jdbcTemplate.update("""
                INSERT INTO daily_risk(account_id, symbol, trading_day, quantity)
                VALUES (?, ?, ?, 0)
                ON CONFLICT (account_id, symbol, trading_day) DO NOTHING
                """, accountId, symbol, tradingDay);

        // Pessimistic lock with NOWAIT — fail fast if another transaction holds the lock
        Long current;
        try {
            current = jdbcTemplate.queryForObject("""
                    SELECT quantity
                    FROM daily_risk
                    WHERE account_id = ? AND symbol = ? AND trading_day = ?
                    FOR UPDATE NOWAIT
                    """, Long.class, accountId, symbol, tradingDay);
        } catch (CannotAcquireLockException exception) {
            log.warn("Risk lock conflict for account={} symbol={} day={}",
                    accountId, symbol, tradingDay, exception);
            throw new PessimisticLockFailedException(
                    accountId,
                    "daily_risk(%s/%s/%s)".formatted(accountId, symbol, tradingDay),
                    exception
            );
        }

        long next = Math.addExact(current == null ? 0 : current, quantity);
        if (next > dailyShareLimit) {
            throw new RiskLimitExceededException(
                    accountId,
                    symbol,
                    next,
                    dailyShareLimit
            );
        }

        jdbcTemplate.update("""
                UPDATE daily_risk
                SET quantity = ?
                WHERE account_id = ? AND symbol = ? AND trading_day = ?
                """, next, accountId, symbol, tradingDay);

        log.debug("Risk reserved: account={} symbol={} qty={} total={}/{}",
                accountId, symbol, quantity, next, dailyShareLimit);
        return next;
    }

    /**
     * Releases previously reserved daily quantity (e.g., on order cancel or reject).
     * Uses standard {@code FOR UPDATE} since release operations are less contention-sensitive.
     */
    @Transactional
    public long releaseDailyQuantity(
            long accountId,
            String symbol,
            long quantity
    ) {
        if (quantity <= 0) {
            throw new IllegalArgumentException("quantity must be positive");
        }
        LocalDate tradingDay = LocalDate.now(clock);

        Long current = jdbcTemplate.queryForObject("""
                SELECT quantity
                FROM daily_risk
                WHERE account_id = ? AND symbol = ? AND trading_day = ?
                FOR UPDATE
                """, Long.class, accountId, symbol, tradingDay);

        if (current == null) {
            log.warn("No risk row to release for account={} symbol={} day={}",
                    accountId, symbol, tradingDay);
            return 0;
        }

        long next = Math.max(0, current - quantity);
        jdbcTemplate.update("""
                UPDATE daily_risk
                SET quantity = ?
                WHERE account_id = ? AND symbol = ? AND trading_day = ?
                """, next, accountId, symbol, tradingDay);

        log.debug("Risk released: account={} symbol={} qty={} total={}/{}",
                accountId, symbol, quantity, next, dailyShareLimit);
        return next;
    }

    /**
     * Reads the current daily quantity without locking (for monitoring/queries).
     */
    @Transactional(readOnly = true)
    public long currentDailyQuantity(long accountId, String symbol) {
        LocalDate tradingDay = LocalDate.now(clock);
        Long current = jdbcTemplate.queryForObject("""
                SELECT quantity
                FROM daily_risk
                WHERE account_id = ? AND symbol = ? AND trading_day = ?
                """, Long.class, accountId, symbol, tradingDay);
        return current == null ? 0 : current;
    }
}
