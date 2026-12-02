package dev.stockexchange.backoffice.reporting;

import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.RestController;

import java.util.List;
import java.util.Map;

/**
 * Query controller for orders and executions from the PostgreSQL read model.
 *
 * <p>Replaces the in-memory gateway query store for production use,
 * providing pagination, filtering, and persistent storage.</p>
 */
@RestController
@RequestMapping("/api/v1")
public class OrderQueryController {
    private final JdbcTemplate jdbcTemplate;

    public OrderQueryController(JdbcTemplate jdbcTemplate) {
        this.jdbcTemplate = jdbcTemplate;
    }

    /**
     * Paginated order list with optional filters.
     *
     * <p>Supports filtering by:
     * <ul>
     *   <li>{@code accountId} — filter by account</li>
     *   <li>{@code symbol} — filter by instrument</li>
     *   <li>{@code status} — filter by order status</li>
     *   <li>{@code side} — filter by BUY/SELL</li>
     * </ul>
     */
    @GetMapping("/orders")
    List<Map<String, Object>> orders(
            @RequestParam(required = false) Long accountId,
            @RequestParam(required = false) String symbol,
            @RequestParam(required = false) String status,
            @RequestParam(required = false) String side,
            @RequestParam(defaultValue = "0") int offset,
            @RequestParam(defaultValue = "50") int limit
    ) {
        int safeLimit = Math.min(Math.max(limit, 1), 200);
        int safeOffset = Math.max(offset, 0);

        StringBuilder sql = new StringBuilder("""
                SELECT order_id, client_order_id, account_id, symbol, side, price,
                       original_quantity, filled_quantity, status, last_sequence
                FROM orders_read_model
                WHERE 1=1
                """);

        // Dynamic filters (safe from SQL injection — values are bound as parameters)
        var params = new java.util.ArrayList<>();
        if (accountId != null) {
            sql.append(" AND account_id = ?");
            params.add(accountId);
        }
        if (symbol != null && !symbol.isBlank()) {
            sql.append(" AND symbol = ?");
            params.add(symbol);
        }
        if (status != null && !status.isBlank()) {
            sql.append(" AND status = ?");
            params.add(status);
        }
        if (side != null && !side.isBlank()) {
            sql.append(" AND side = ?");
            params.add(side);
        }

        sql.append(" ORDER BY last_sequence DESC LIMIT ? OFFSET ?");
        params.add(safeLimit);
        params.add(safeOffset);

        return jdbcTemplate.queryForList(sql.toString(), params.toArray());
    }

    /**
     * Get a single order by exchange-assigned order ID.
     */
    @GetMapping("/orders/by-id/{orderId}")
    Map<String, Object> orderById(@PathVariable long orderId) {
        var results = jdbcTemplate.queryForList("""
                SELECT order_id, client_order_id, account_id, symbol, side, price,
                       original_quantity, filled_quantity, status, last_sequence
                FROM orders_read_model
                WHERE order_id = ?
                """, orderId);
        if (results.isEmpty()) {
            throw new org.springframework.web.server.ResponseStatusException(
                    org.springframework.http.HttpStatus.NOT_FOUND,
                    "Order not found: " + orderId
            );
        }
        return results.getFirst();
    }

    /**
     * Get orders by account ID with pagination.
     */
    @GetMapping("/accounts/{accountId}/orders")
    List<Map<String, Object>> ordersByAccount(
            @PathVariable long accountId,
            @RequestParam(defaultValue = "0") int offset,
            @RequestParam(defaultValue = "50") int limit
    ) {
        int safeLimit = Math.min(Math.max(limit, 1), 200);
        return jdbcTemplate.queryForList("""
                SELECT order_id, client_order_id, account_id, symbol, side, price,
                       original_quantity, filled_quantity, status, last_sequence
                FROM orders_read_model
                WHERE account_id = ?
                ORDER BY last_sequence DESC
                LIMIT ? OFFSET ?
                """, accountId, safeLimit, Math.max(offset, 0));
    }

    /**
     * Paginated executions list with optional symbol filter.
     */
    @GetMapping("/executions")
    List<Map<String, Object>> executions(
            @RequestParam(required = false) String symbol,
            @RequestParam(defaultValue = "0") int offset,
            @RequestParam(defaultValue = "50") int limit
    ) {
        int safeLimit = Math.min(Math.max(limit, 1), 200);

        if (symbol != null && !symbol.isBlank()) {
            return jdbcTemplate.queryForList("""
                    SELECT execution_id, sequence, buy_order_id, sell_order_id,
                           symbol, price, quantity
                    FROM executions_read_model
                    WHERE symbol = ?
                    ORDER BY sequence DESC
                    LIMIT ? OFFSET ?
                    """, symbol, safeLimit, Math.max(offset, 0));
        }

        return jdbcTemplate.queryForList("""
                SELECT execution_id, sequence, buy_order_id, sell_order_id,
                       symbol, price, quantity
                FROM executions_read_model
                ORDER BY sequence DESC
                LIMIT ? OFFSET ?
                """, safeLimit, Math.max(offset, 0));
    }

    /**
     * Get positions for an account.
     */
    @GetMapping("/accounts/{accountId}/positions")
    List<Map<String, Object>> positions(@PathVariable long accountId) {
        return jdbcTemplate.queryForList("""
                SELECT account_id, symbol, quantity, avg_cost, updated_at
                FROM positions
                WHERE account_id = ?
                ORDER BY symbol
                """, accountId);
    }

    /**
     * Get settlement history for an account.
     */
    @GetMapping("/accounts/{accountId}/settlements")
    List<Map<String, Object>> settlements(
            @PathVariable long accountId,
            @RequestParam(defaultValue = "0") int offset,
            @RequestParam(defaultValue = "50") int limit
    ) {
        int safeLimit = Math.min(Math.max(limit, 1), 200);
        return jdbcTemplate.queryForList("""
                SELECT execution_id, buyer_account_id, seller_account_id,
                       symbol, price, quantity, total_amount, fee_amount, settled_at
                FROM settlement_journal
                WHERE buyer_account_id = ? OR seller_account_id = ?
                ORDER BY settled_at DESC
                LIMIT ? OFFSET ?
                """, accountId, accountId, safeLimit, Math.max(offset, 0));
    }
}
