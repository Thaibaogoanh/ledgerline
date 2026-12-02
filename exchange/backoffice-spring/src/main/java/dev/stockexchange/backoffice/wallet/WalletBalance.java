package dev.stockexchange.backoffice.wallet;

public record WalletBalance(
        long accountId,
        String currency,
        long available,
        long reserved
) {
    public WalletBalance {
        if (available < 0 || reserved < 0) {
            throw new IllegalArgumentException("Wallet amounts cannot be negative");
        }
    }
}
