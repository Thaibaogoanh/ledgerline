package dev.stockexchange.backoffice.product;

import org.springframework.cache.annotation.CacheEvict;
import org.springframework.cache.annotation.Cacheable;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Service;

import java.util.List;
import java.util.Map;

/**
 * Product master service — registry of tradable instruments.
 *
 * <p>Validates symbol existence, provides tick/lot size metadata, and checks
 * trading hours and halt status. Results are cached in Redis for fast
 * pre-trade lookups.</p>
 */
@Service
public class ProductMasterService {
    private final JdbcTemplate jdbcTemplate;

    public ProductMasterService(JdbcTemplate jdbcTemplate) {
        this.jdbcTemplate = jdbcTemplate;
    }

    /**
     * Gets product metadata by symbol. Cached in Redis for 5 minutes.
     *
     * @return product metadata or {@code null} if the symbol is not listed
     */
    @Cacheable(value = "product-master", key = "#symbol")
    public Map<String, Object> getProduct(String symbol) {
        var results = jdbcTemplate.queryForList("""
                SELECT symbol, name, currency, tick_size, lot_size, price_scale,
                       status, trading_start, trading_end
                FROM product_master
                WHERE symbol = ?
                """, symbol);
        return results.isEmpty() ? null : results.getFirst();
    }

    /**
     * Lists all active products. Cached in Redis.
     */
    @Cacheable(value = "product-master", key = "'all-active'")
    public List<Map<String, Object>> listActiveProducts() {
        return jdbcTemplate.queryForList("""
                SELECT symbol, name, currency, tick_size, lot_size, price_scale,
                       status, trading_start, trading_end
                FROM product_master
                WHERE status = 'ACTIVE'
                ORDER BY symbol
                """);
    }

    /**
     * Checks if a symbol is valid and currently tradable.
     *
     * @return {@code true} if the symbol exists and has status ACTIVE
     */
    public boolean isTradable(String symbol) {
        Map<String, Object> product = getProduct(symbol);
        return product != null && "ACTIVE".equals(product.get("status"));
    }

    /**
     * Checks if a symbol is halted.
     */
    public boolean isHalted(String symbol) {
        Map<String, Object> product = getProduct(symbol);
        return product != null && "HALTED".equals(product.get("status"));
    }

    /**
     * Validates price against tick size for the given symbol.
     *
     * @return {@code true} if the price is a valid multiple of the tick size
     */
    public boolean isValidPrice(String symbol, long price) {
        Map<String, Object> product = getProduct(symbol);
        if (product == null) {
            return false;
        }
        long tickSize = ((Number) product.get("tick_size")).longValue();
        return price > 0 && price % tickSize == 0;
    }

    /**
     * Validates quantity against lot size for the given symbol.
     *
     * @return {@code true} if the quantity is a valid multiple of the lot size
     */
    public boolean isValidQuantity(String symbol, long quantity) {
        Map<String, Object> product = getProduct(symbol);
        if (product == null) {
            return false;
        }
        long lotSize = ((Number) product.get("lot_size")).longValue();
        return quantity > 0 && quantity % lotSize == 0;
    }

    /**
     * Adds a new product to the registry.
     */
    @CacheEvict(value = "product-master", allEntries = true)
    public void addProduct(
            String symbol, String name, String currency,
            long tickSize, long lotSize, int priceScale
    ) {
        jdbcTemplate.update("""
                INSERT INTO product_master(symbol, name, currency, tick_size, lot_size, price_scale)
                VALUES (?, ?, ?, ?, ?, ?)
                ON CONFLICT (symbol) DO UPDATE SET
                    name = EXCLUDED.name,
                    currency = EXCLUDED.currency,
                    tick_size = EXCLUDED.tick_size,
                    lot_size = EXCLUDED.lot_size,
                    price_scale = EXCLUDED.price_scale
                """, symbol, name, currency, tickSize, lotSize, priceScale);
    }

    /**
     * Updates the trading status of a product (ACTIVE, HALTED, DELISTED).
     */
    @CacheEvict(value = "product-master", allEntries = true)
    public void updateStatus(String symbol, String status) {
        jdbcTemplate.update("""
                UPDATE product_master SET status = ? WHERE symbol = ?
                """, status, symbol);
    }
}
