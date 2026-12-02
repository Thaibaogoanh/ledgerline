package dev.stockexchange.backoffice.settlement;

import dev.stockexchange.backoffice.wallet.PessimisticLockFailedException;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.dao.CannotAcquireLockException;
import org.springframework.dao.DuplicateKeyException;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;

/**
 * Post-trade settlement service. Processes executions by transferring cash
 * and positions between buyer and seller accounts.
 *
 * <h3>Pessimistic locking strategy — deadlock prevention</h3>
 * When settling, we must lock <b>both</b> the buyer and seller wallet rows.
 * To prevent deadlock when two concurrent settlements involve overlapping
 * accounts (e.g., A↔B and B↔A), we always acquire locks in
 * <b>ascending accountId order</b>.
 *
 * <h3>Idempotency</h3>
 * The {@code settlement_journal.execution_id} column has a UNIQUE constraint.
 * Re-processing the same execution is silently skipped.
 *
 * <h3>Fee calculation</h3>
 * Trading fees are deducted from the seller's proceeds. The fee rate is read
 * from the {@code fee_schedule} table (default: 10 bps = 0.1%).
 */
@Service
public class SettlementService {
    private static final Logger log = LoggerFactory.getLogger(SettlementService.class);

    private final JdbcTemplate jdbcTemplate;

    public SettlementService(JdbcTemplate jdbcTemplate) {
        this.jdbcTemplate = jdbcTemplate;
    }

    /**
     * Settles a single execution atomically within one database transaction.
     *
     * @param executionId      unique execution identifier (idempotency key)
     * @param buyerAccountId   buyer account
     * @param sellerAccountId  seller account
     * @param symbol           traded instrument
     * @param price            execution price (integer minor units)
     * @param quantity         executed quantity
     * @return {@code true} if settled, {@code false} if already settled (idempotent skip)
     * @throws PessimisticLockFailedException if either wallet is locked by another transaction
     */
    @Transactional
    public boolean settleExecution(
            long executionId,
            long buyerAccountId,
            long sellerAccountId,
            String symbol,
            long price,
            long quantity
    ) {
        // Idempotency check — skip if already settled
        if (isAlreadySettled(executionId)) {
            log.debug("Execution {} already settled, skipping", executionId);
            return false;
        }

        long totalAmount = Math.multiplyExact(price, quantity);
        long feeAmount = calculateFee(symbol, totalAmount);
        long sellerProceeds = totalAmount - feeAmount;

        // Lock wallets in ascending accountId order to prevent deadlock
        long firstAccount = Math.min(buyerAccountId, sellerAccountId);
        long secondAccount = Math.max(buyerAccountId, sellerAccountId);

        try {
            lockWallet(firstAccount);
            if (firstAccount != secondAccount) {
                lockWallet(secondAccount);
            }
        } catch (CannotAcquireLockException exception) {
            throw new PessimisticLockFailedException(
                    firstAccount,
                    "settlement(%d)".formatted(executionId),
                    exception
            );
        }

        // 1. Debit buyer: move from reserved → gone
        jdbcTemplate.update("""
                UPDATE wallet_balances
                SET reserved = reserved - ?, version = version + 1
                WHERE account_id = ? AND currency = 'USD'
                """, totalAmount, buyerAccountId);

        // 2. Credit seller: add proceeds to available
        jdbcTemplate.update("""
                UPDATE wallet_balances
                SET available = available + ?, version = version + 1
                WHERE account_id = ? AND currency = 'USD'
                """, sellerProceeds, sellerAccountId);

        // 3. Update positions — credit buyer, debit seller
        upsertPosition(buyerAccountId, symbol, quantity, price);
        debitPosition(sellerAccountId, symbol, quantity);

        // 4. Record ledger entries
        insertLedger(buyerAccountId, "SETTLE_DEBIT", totalAmount, "exec-" + executionId);
        insertLedger(sellerAccountId, "SETTLE_CREDIT", sellerProceeds, "exec-" + executionId);
        if (feeAmount > 0) {
            insertLedger(sellerAccountId, "TRADING_FEE", feeAmount, "fee-exec-" + executionId);
        }

        // 5. Record in settlement journal (idempotency marker)
        try {
            jdbcTemplate.update("""
                    INSERT INTO settlement_journal(
                        execution_id, buyer_account_id, seller_account_id,
                        symbol, price, quantity, total_amount, fee_amount
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                    """,
                    executionId, buyerAccountId, sellerAccountId,
                    symbol, price, quantity, totalAmount, feeAmount);
        } catch (DuplicateKeyException ignored) {
            log.debug("Settlement journal already contains execution {}", executionId);
            return false;
        }

        log.info("Settled execution {}: buyer={} seller={} symbol={} qty={} amount={} fee={}",
                executionId, buyerAccountId, sellerAccountId, symbol, quantity, totalAmount, feeAmount);
        return true;
    }

    private boolean isAlreadySettled(long executionId) {
        Integer count = jdbcTemplate.queryForObject("""
                SELECT COUNT(*) FROM settlement_journal WHERE execution_id = ?
                """, Integer.class, executionId);
        return count != null && count > 0;
    }

    private void lockWallet(long accountId) {
        jdbcTemplate.queryForObject("""
                SELECT 1 FROM wallet_balances
                WHERE account_id = ? AND currency = 'USD'
                FOR UPDATE NOWAIT
                """, Integer.class, accountId);
    }

    private long calculateFee(String symbol, long totalAmount) {
        Integer rateBps = jdbcTemplate.queryForObject("""
                SELECT rate_bps FROM fee_schedule
                WHERE fee_type = 'TRADING'
                AND (symbol = ? OR symbol IS NULL)
                AND effective_from <= CURRENT_DATE
                AND (effective_to IS NULL OR effective_to >= CURRENT_DATE)
                ORDER BY symbol NULLS LAST
                LIMIT 1
                """, Integer.class, symbol);

        if (rateBps == null || rateBps == 0) {
            return 0;
        }
        // 1 bps = 0.01%, so fee = totalAmount * rateBps / 10000
        return totalAmount * rateBps / 10_000;
    }

    private void upsertPosition(long accountId, String symbol, long quantity, long price) {
        jdbcTemplate.update("""
                INSERT INTO positions(account_id, symbol, quantity, avg_cost, updated_at)
                VALUES (?, ?, ?, ?, now())
                ON CONFLICT (account_id, symbol) DO UPDATE SET
                    avg_cost = (positions.avg_cost * positions.quantity + EXCLUDED.avg_cost * EXCLUDED.quantity)
                              / (positions.quantity + EXCLUDED.quantity),
                    quantity = positions.quantity + EXCLUDED.quantity,
                    version = positions.version + 1,
                    updated_at = now()
                """, accountId, symbol, quantity, price);
    }

    private void debitPosition(long accountId, String symbol, long quantity) {
        jdbcTemplate.update("""
                UPDATE positions
                SET quantity = quantity - ?,
                    version = version + 1,
                    updated_at = now()
                WHERE account_id = ? AND symbol = ?
                """, quantity, accountId, symbol);
    }

    private void insertLedger(long accountId, String type, long amount, String reference) {
        jdbcTemplate.update("""
                INSERT INTO ledger_entries(account_id, currency, entry_type, amount, reference)
                VALUES (?, 'USD', ?, ?, ?)
                """, accountId, type, amount, reference);
    }
}
