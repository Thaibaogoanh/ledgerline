package dev.stockexchange.backoffice.wallet;

public final class WalletPolicy {
    private WalletPolicy() {
    }

    public static WalletBalance reserve(WalletBalance balance, long amount) {
        requirePositive(amount);
        if (balance.available() < amount) {
            throw new InsufficientFundsException(
                    balance.accountId(),
                    amount,
                    balance.available()
            );
        }
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                balance.available() - amount,
                balance.reserved() + amount
        );
    }

    public static WalletBalance release(WalletBalance balance, long amount) {
        requirePositive(amount);
        if (balance.reserved() < amount) {
            throw new IllegalStateException("Cannot release more than reserved");
        }
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                balance.available() + amount,
                balance.reserved() - amount
        );
    }

    public static WalletBalance settleDebit(WalletBalance balance, long amount) {
        requirePositive(amount);
        if (balance.reserved() < amount) {
            throw new IllegalStateException("Cannot settle more than reserved");
        }
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                balance.available(),
                balance.reserved() - amount
        );
    }

    public static WalletBalance credit(WalletBalance balance, long amount) {
        requirePositive(amount);
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                Math.addExact(balance.available(), amount),
                balance.reserved()
        );
    }

    /**
     * Settles a credit — adds funds from a completed sale directly to available balance.
     * Used during post-trade settlement to credit the seller.
     */
    public static WalletBalance settleCredit(WalletBalance balance, long amount) {
        requirePositive(amount);
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                Math.addExact(balance.available(), amount),
                balance.reserved()
        );
    }

    /**
     * Withdraws funds from the available balance (e.g., bank withdrawal).
     *
     * @throws InsufficientFundsException if available balance is less than amount
     */
    public static WalletBalance withdraw(WalletBalance balance, long amount) {
        requirePositive(amount);
        if (balance.available() < amount) {
            throw new InsufficientFundsException(
                    balance.accountId(),
                    amount,
                    balance.available()
            );
        }
        return new WalletBalance(
                balance.accountId(),
                balance.currency(),
                balance.available() - amount,
                balance.reserved()
        );
    }

    private static void requirePositive(long amount) {
        if (amount <= 0) {
            throw new IllegalArgumentException("amount must be positive");
        }
    }
}
