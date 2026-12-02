package dev.stockexchange.backoffice.wallet;

public final class InsufficientFundsException extends RuntimeException {
    public InsufficientFundsException(
            long accountId,
            long required,
            long available
    ) {
        super("Account %d requires %d but only %d is available"
                .formatted(accountId, required, available));
    }
}
