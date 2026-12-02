package dev.stockexchange.backoffice.wallet;

import dev.stockexchange.backoffice.outbox.OutboxWriter;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.dao.CannotAcquireLockException;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;

import java.util.Map;

/**
 * Manages wallet balances using pessimistic locking for safe concurrent access.
 *
 * <h3>Locking strategies</h3>
 * <ul>
 *   <li><b>{@code FOR UPDATE}</b> — used for standard operations (deposit, release)
 *       where moderate contention is expected and blocking is acceptable.</li>
 *   <li><b>{@code FOR UPDATE NOWAIT}</b> — used for latency-sensitive operations
 *       (reserve, settle) to fail fast rather than block the caller.
 *       Callers receive a {@link PessimisticLockFailedException} mapped to HTTP 409.</li>
 *   <li><b>{@code FOR UPDATE SKIP LOCKED}</b> — used internally by batch
 *       operations where skipping a locked row is preferable to waiting.</li>
 * </ul>
 *
 * <h3>Retry policy</h3>
 * Operations that use {@code NOWAIT} should be retried by the caller (e.g., gateway
 * or orchestrator) after a short back-off. The service itself does not retry to keep
 * transaction scope minimal and avoid holding database connections.
 */
@Service
public class WalletService {
    private static final Logger log = LoggerFactory.getLogger(WalletService.class);

    private final JdbcTemplate jdbcTemplate;
    private final OutboxWriter outboxWriter;

    public WalletService(
            JdbcTemplate jdbcTemplate,
            OutboxWriter outboxWriter
    ) {
        this.jdbcTemplate = jdbcTemplate;
        this.outboxWriter = outboxWriter;
    }

    // ── Create ──────────────────────────────────────────────────────────────

    @Transactional
    public WalletBalance open(long accountId, String currency) {
        jdbcTemplate.update("""
                INSERT INTO wallet_balances(account_id, currency, available, reserved)
                VALUES (?, ?, 0, 0)
                ON CONFLICT (account_id, currency) DO NOTHING
                """, accountId, currency);
        return get(accountId, currency);
    }

    // ── Deposit ─────────────────────────────────────────────────────────────

    @Transactional
    public WalletBalance deposit(
            long accountId,
            String currency,
            long amount,
            String reference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE);
        WalletBalance after = WalletPolicy.credit(before, amount);
        persist(after);
        ledger(accountId, currency, "DEPOSIT", amount, reference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsDeposited",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "reference", reference
                )
        );
        return after;
    }

    // ── Reserve (fail-fast with NOWAIT) ─────────────────────────────────────

    /**
     * Reserves funds for a pending order. Uses {@code FOR UPDATE NOWAIT} so that
     * concurrent reserve attempts for the same wallet fail immediately rather than
     * queueing behind each other — critical for pre-trade latency.
     *
     * @throws PessimisticLockFailedException if the wallet row is already locked
     * @throws InsufficientFundsException     if available balance is insufficient
     */
    @Transactional
    public WalletBalance reserve(
            long accountId,
            String currency,
            long amount,
            String orderReference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE_NOWAIT);
        WalletBalance after = WalletPolicy.reserve(before, amount);
        persist(after);
        ledger(accountId, currency, "RESERVE", amount, orderReference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsReserved",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "orderReference", orderReference
                )
        );
        return after;
    }

    // ── Release ─────────────────────────────────────────────────────────────

    @Transactional
    public WalletBalance release(
            long accountId,
            String currency,
            long amount,
            String orderReference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE);
        WalletBalance after = WalletPolicy.release(before, amount);
        persist(after);
        ledger(accountId, currency, "RELEASE", amount, orderReference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsReleased",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "orderReference", orderReference
                )
        );
        return after;
    }

    // ── Settle debit (buyer pays from reserved) ─────────────────────────────

    /**
     * Settles a debit — deducts from the reserved balance after an execution fill.
     * Uses {@code FOR UPDATE NOWAIT} because settlement must not stall.
     */
    @Transactional
    public WalletBalance settleDebit(
            long accountId,
            String currency,
            long amount,
            String executionReference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE_NOWAIT);
        WalletBalance after = WalletPolicy.settleDebit(before, amount);
        persist(after);
        ledger(accountId, currency, "SETTLE_DEBIT", amount, executionReference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsSettledDebit",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "executionReference", executionReference
                )
        );
        return after;
    }

    // ── Settle credit (seller receives funds) ───────────────────────────────

    /**
     * Settles a credit — adds funds to available balance from a completed sale.
     * Uses {@code FOR UPDATE NOWAIT} because settlement must not stall.
     */
    @Transactional
    public WalletBalance settleCredit(
            long accountId,
            String currency,
            long amount,
            String executionReference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE_NOWAIT);
        WalletBalance after = WalletPolicy.settleCredit(before, amount);
        persist(after);
        ledger(accountId, currency, "SETTLE_CREDIT", amount, executionReference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsSettledCredit",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "executionReference", executionReference
                )
        );
        return after;
    }

    // ── Withdraw ────────────────────────────────────────────────────────────

    /**
     * Withdraws funds from available balance (bank withdrawal, external transfer).
     *
     * @throws InsufficientFundsException if available balance is insufficient
     */
    @Transactional
    public WalletBalance withdraw(
            long accountId,
            String currency,
            long amount,
            String reference
    ) {
        WalletBalance before = lock(accountId, currency, LockingStrategy.FOR_UPDATE_NOWAIT);
        WalletBalance after = WalletPolicy.withdraw(before, amount);
        persist(after);
        ledger(accountId, currency, "WITHDRAW", amount, reference);
        outboxWriter.append(
                "wallet",
                Long.toString(accountId),
                "FundsWithdrawn",
                Map.of(
                        "accountId", accountId,
                        "currency", currency,
                        "amount", amount,
                        "reference", reference
                )
        );
        return after;
    }

    // ── Read ────────────────────────────────────────────────────────────────

    @Transactional(readOnly = true)
    public WalletBalance get(long accountId, String currency) {
        return jdbcTemplate.queryForObject("""
                SELECT account_id, currency, available, reserved
                FROM wallet_balances
                WHERE account_id = ? AND currency = ?
                """,
                (resultSet, rowNumber) -> new WalletBalance(
                        resultSet.getLong("account_id"),
                        resultSet.getString("currency"),
                        resultSet.getLong("available"),
                        resultSet.getLong("reserved")
                ),
                accountId,
                currency
        );
    }

    // ── Internal locking ────────────────────────────────────────────────────

    /**
     * Acquires a row-level pessimistic lock on the wallet using the specified strategy.
     *
     * <p>If the strategy is {@link LockingStrategy#FOR_UPDATE_NOWAIT} and the row is
     * already locked, PostgreSQL raises {@code 55P03 (lock_not_available)} which
     * Spring translates to {@link CannotAcquireLockException}. We catch it and throw
     * a domain-specific {@link PessimisticLockFailedException}.</p>
     */
    private WalletBalance lock(long accountId, String currency, LockingStrategy strategy) {
        try {
            return jdbcTemplate.queryForObject(
                    "SELECT account_id, currency, available, reserved "
                            + "FROM wallet_balances "
                            + "WHERE account_id = ? AND currency = ? "
                            + strategy.toSql(),
                    (resultSet, rowNumber) -> new WalletBalance(
                            resultSet.getLong("account_id"),
                            resultSet.getString("currency"),
                            resultSet.getLong("available"),
                            resultSet.getLong("reserved")
                    ),
                    accountId,
                    currency
            );
        } catch (CannotAcquireLockException exception) {
            log.warn("Pessimistic lock failed for wallet account={} currency={} strategy={}",
                    accountId, currency, strategy, exception);
            throw new PessimisticLockFailedException(
                    accountId,
                    "wallet(%s/%s)".formatted(accountId, currency),
                    exception
            );
        }
    }

    private void persist(WalletBalance balance) {
        jdbcTemplate.update("""
                UPDATE wallet_balances
                SET available = ?, reserved = ?, version = version + 1
                WHERE account_id = ? AND currency = ?
                """,
                balance.available(),
                balance.reserved(),
                balance.accountId(),
                balance.currency()
        );
    }

    private void ledger(
            long accountId,
            String currency,
            String type,
            long amount,
            String reference
    ) {
        jdbcTemplate.update("""
                INSERT INTO ledger_entries(
                    account_id, currency, entry_type, amount, reference
                ) VALUES (?, ?, ?, ?, ?)
                """,
                accountId,
                currency,
                type,
                amount,
                reference
        );
    }
}
