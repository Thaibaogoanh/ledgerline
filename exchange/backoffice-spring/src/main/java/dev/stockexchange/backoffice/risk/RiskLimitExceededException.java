package dev.stockexchange.backoffice.risk;

public final class RiskLimitExceededException extends RuntimeException {
    public RiskLimitExceededException(
            long accountId,
            String symbol,
            long attempted,
            long limit
    ) {
        super(("Daily risk limit exceeded: account=%d symbol=%s " +
                "attempted=%d limit=%d")
                .formatted(accountId, symbol, attempted, limit));
    }
}
