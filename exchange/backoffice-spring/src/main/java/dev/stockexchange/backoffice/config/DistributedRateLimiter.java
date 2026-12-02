package dev.stockexchange.backoffice.config;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.data.redis.core.StringRedisTemplate;
import org.springframework.data.redis.core.script.DefaultRedisScript;
import org.springframework.stereotype.Component;

import java.util.List;

/**
 * Redis-based sliding window rate limiter for distributed deployments.
 *
 * <p>Uses a Lua script for atomic check-and-increment, ensuring correctness
 * even when multiple gateway replicas share the same Redis instance.</p>
 *
 * <h3>Algorithm</h3>
 * Uses a sorted set with timestamp-scored entries. For each request:
 * <ol>
 *   <li>Remove entries older than the window (1 second)</li>
 *   <li>Count remaining entries</li>
 *   <li>If count &lt; limit, add the current request and allow</li>
 *   <li>Otherwise reject</li>
 * </ol>
 */
@Component
public class DistributedRateLimiter {
    private static final Logger log = LoggerFactory.getLogger(DistributedRateLimiter.class);

    private static final String LUA_SCRIPT = """
            local key = KEYS[1]
            local limit = tonumber(ARGV[1])
            local window = tonumber(ARGV[2])
            local now = tonumber(ARGV[3])
            
            -- Remove expired entries
            redis.call('ZREMRANGEBYSCORE', key, 0, now - window)
            
            -- Count current entries
            local count = redis.call('ZCARD', key)
            
            if count < limit then
                -- Add this request
                redis.call('ZADD', key, now, now .. '-' .. math.random(1000000))
                -- Set expiry on the key
                redis.call('PEXPIRE', key, window)
                return 1
            else
                return 0
            end
            """;

    private final StringRedisTemplate redisTemplate;
    private final DefaultRedisScript<Long> rateLimitScript;
    private final int limit;
    private final long windowMillis;

    public DistributedRateLimiter(
            StringRedisTemplate redisTemplate,
            @Value("${exchange.rate-limit.orders-per-second:1000}") int limit
    ) {
        this.redisTemplate = redisTemplate;
        this.limit = limit;
        this.windowMillis = 1000; // 1 second window

        this.rateLimitScript = new DefaultRedisScript<>();
        this.rateLimitScript.setScriptText(LUA_SCRIPT);
        this.rateLimitScript.setResultType(Long.class);
    }

    /**
     * Checks if the given account is allowed to make a request.
     *
     * @param accountId the account to rate-limit
     * @return {@code true} if allowed, {@code false} if rate limited
     */
    public boolean allow(long accountId) {
        try {
            String key = "rate-limit:account:" + accountId;
            Long result = redisTemplate.execute(
                    rateLimitScript,
                    List.of(key),
                    String.valueOf(limit),
                    String.valueOf(windowMillis),
                    String.valueOf(System.currentTimeMillis())
            );
            return result != null && result == 1;
        } catch (Exception exception) {
            // If Redis is unavailable, fall through (allow the request)
            // In production, this should be configurable (fail-open vs fail-closed)
            log.warn("Redis rate limiter unavailable, allowing request: {}", exception.getMessage());
            return true;
        }
    }
}
