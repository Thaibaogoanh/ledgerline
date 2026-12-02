package dev.stockexchange.backoffice.reporting;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.contracts.Execution;
import dev.stockexchange.contracts.OrderResult;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.kafka.annotation.KafkaListener;
import org.springframework.stereotype.Component;
import org.springframework.transaction.annotation.Transactional;

/**
 * Kafka consumer that projects trading results into the PostgreSQL read model.
 *
 * <h3>Fix: Resting order projection (issue 38.3)</h3>
 * When an incoming order crosses a resting order, the engine only emits an
 * {@link OrderResult} for the incoming order. The resting order's status
 * change (PARTIALLY_FILLED or FILLED) was previously lost.
 *
 * <p>This consumer now uses execution data to update <b>both</b> the incoming
 * and resting orders in the read model — computing the resting order's new
 * filled quantity from execution records.</p>
 */
@Component
public class TradingResultConsumer {
    private static final Logger log = LoggerFactory.getLogger(TradingResultConsumer.class);

    private final ObjectMapper objectMapper;
    private final JdbcTemplate jdbcTemplate;

    public TradingResultConsumer(
            ObjectMapper objectMapper,
            JdbcTemplate jdbcTemplate
    ) {
        this.objectMapper = objectMapper;
        this.jdbcTemplate = jdbcTemplate;
    }

    @KafkaListener(
            topics = "trading-order-results",
            groupId = "backoffice-order-projection"
    )
    @Transactional
    public void consume(String payload) {
        OrderResult result = parse(payload);
        if (!result.accepted() || result.orderId() == 0) {
            return;
        }

        // 1. Upsert the incoming order (same as before)
        upsertOrder(result);

        // 2. Fix: update resting orders affected by this order's executions
        for (Execution execution : result.executions()) {
            updateRestingOrderFromExecution(execution, result);
        }
    }

    /**
     * Upserts the incoming order into the read model.
     */
    private void upsertOrder(OrderResult result) {
        jdbcTemplate.update("""
                INSERT INTO orders_read_model(
                    order_id, client_order_id, account_id, symbol, side, price,
                    original_quantity, filled_quantity, status, last_sequence
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT (order_id) DO UPDATE SET
                    filled_quantity = EXCLUDED.filled_quantity,
                    status = EXCLUDED.status,
                    last_sequence = EXCLUDED.last_sequence
                WHERE orders_read_model.last_sequence < EXCLUDED.last_sequence
                """,
                result.orderId(),
                result.clientOrderId(),
                result.accountId(),
                result.symbol(),
                result.side().name(),
                result.price(),
                result.originalQuantity(),
                result.filledQuantity(),
                result.status().name(),
                result.sequence()
        );
    }

    /**
     * Updates the <b>resting</b> (contra) order based on execution data.
     *
     * <p>The resting order is identified by the execution's buyOrderId/sellOrderId
     * that differs from the incoming order's ID. We increment its filled quantity
     * and update its status based on whether remaining quantity is zero.</p>
     */
    private void updateRestingOrderFromExecution(Execution execution, OrderResult incomingResult) {
        // Determine which order ID is the resting one (not the incoming)
        long restingOrderId;
        if (execution.buyOrderId() == incomingResult.orderId()) {
            restingOrderId = execution.sellOrderId();
        } else {
            restingOrderId = execution.buyOrderId();
        }

        // Update resting order: add to filled, recompute status
        int updated = jdbcTemplate.update("""
                UPDATE orders_read_model
                SET filled_quantity = filled_quantity + ?,
                    status = CASE
                        WHEN filled_quantity + ? >= original_quantity THEN 'FILLED'
                        ELSE 'PARTIALLY_FILLED'
                    END,
                    last_sequence = GREATEST(last_sequence, ?)
                WHERE order_id = ?
                  AND last_sequence < ?
                """,
                execution.quantity(),
                execution.quantity(),
                execution.sequence(),
                restingOrderId,
                execution.sequence()
        );

        if (updated > 0) {
            log.debug("Updated resting order {} from execution {}: +{} qty",
                    restingOrderId, execution.executionId(), execution.quantity());
        }
    }

    /**
     * Inserts execution records (idempotent by execution_id).
     */
    @KafkaListener(
            topics = "trading-executions",
            groupId = "backoffice-execution-projection"
    )
    @Transactional
    public void consumeExecution(String payload) {
        Execution execution = parseExecution(payload);
        jdbcTemplate.update("""
                INSERT INTO executions_read_model(
                    execution_id, sequence, buy_order_id, sell_order_id,
                    symbol, price, quantity
                ) VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT (execution_id) DO NOTHING
                """,
                execution.executionId(),
                execution.sequence(),
                execution.buyOrderId(),
                execution.sellOrderId(),
                execution.symbol(),
                execution.price(),
                execution.quantity()
        );
    }

    private OrderResult parse(String payload) {
        try {
            return objectMapper.readValue(payload, OrderResult.class);
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException(
                    "Invalid trading-order-results payload",
                    exception
            );
        }
    }

    private Execution parseExecution(String payload) {
        try {
            return objectMapper.readValue(payload, Execution.class);
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException(
                    "Invalid trading-executions payload",
                    exception
            );
        }
    }
}
