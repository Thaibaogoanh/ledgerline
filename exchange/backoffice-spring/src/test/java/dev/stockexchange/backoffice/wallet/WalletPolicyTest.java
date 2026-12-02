package dev.stockexchange.backoffice.wallet;

import org.junit.jupiter.api.Test;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

/**
 * Unit tests for {@link WalletPolicy} — pure domain logic, no database needed.
 */
class WalletPolicyTest {
    private static final WalletBalance BASE = new WalletBalance(101, "USD", 100_000, 0);

    @Test
    void reserve_reduces_available_increases_reserved() {
        WalletBalance after = WalletPolicy.reserve(BASE, 30_000);
        assertThat(after.available()).isEqualTo(70_000);
        assertThat(after.reserved()).isEqualTo(30_000);
    }

    @Test
    void reserve_preserves_total() {
        WalletBalance after = WalletPolicy.reserve(BASE, 30_000);
        assertThat(after.available() + after.reserved())
                .isEqualTo(BASE.available() + BASE.reserved());
    }

    @Test
    void reserve_rejects_insufficient_funds() {
        assertThatThrownBy(() -> WalletPolicy.reserve(BASE, 200_000))
                .isInstanceOf(InsufficientFundsException.class);
    }

    @Test
    void release_restores_available() {
        WalletBalance reserved = new WalletBalance(101, "USD", 70_000, 30_000);
        WalletBalance after = WalletPolicy.release(reserved, 20_000);
        assertThat(after.available()).isEqualTo(90_000);
        assertThat(after.reserved()).isEqualTo(10_000);
    }

    @Test
    void release_rejects_over_reserved() {
        WalletBalance reserved = new WalletBalance(101, "USD", 70_000, 30_000);
        assertThatThrownBy(() -> WalletPolicy.release(reserved, 50_000))
                .isInstanceOf(IllegalStateException.class);
    }

    @Test
    void settleDebit_reduces_reserved() {
        WalletBalance reserved = new WalletBalance(101, "USD", 70_000, 30_000);
        WalletBalance after = WalletPolicy.settleDebit(reserved, 20_000);
        assertThat(after.available()).isEqualTo(70_000);
        assertThat(after.reserved()).isEqualTo(10_000);
    }

    @Test
    void settleDebit_rejects_over_reserved() {
        WalletBalance reserved = new WalletBalance(101, "USD", 70_000, 30_000);
        assertThatThrownBy(() -> WalletPolicy.settleDebit(reserved, 50_000))
                .isInstanceOf(IllegalStateException.class);
    }

    @Test
    void credit_increases_available() {
        WalletBalance after = WalletPolicy.credit(BASE, 50_000);
        assertThat(after.available()).isEqualTo(150_000);
        assertThat(after.reserved()).isEqualTo(0);
    }

    @Test
    void settleCredit_increases_available() {
        WalletBalance after = WalletPolicy.settleCredit(BASE, 25_000);
        assertThat(after.available()).isEqualTo(125_000);
    }

    @Test
    void withdraw_reduces_available() {
        WalletBalance after = WalletPolicy.withdraw(BASE, 40_000);
        assertThat(after.available()).isEqualTo(60_000);
        assertThat(after.reserved()).isEqualTo(0);
    }

    @Test
    void withdraw_rejects_insufficient_funds() {
        assertThatThrownBy(() -> WalletPolicy.withdraw(BASE, 200_000))
                .isInstanceOf(InsufficientFundsException.class);
    }

    @Test
    void all_operations_reject_non_positive_amount() {
        assertThatThrownBy(() -> WalletPolicy.reserve(BASE, 0))
                .isInstanceOf(IllegalArgumentException.class);
        assertThatThrownBy(() -> WalletPolicy.reserve(BASE, -1))
                .isInstanceOf(IllegalArgumentException.class);
        assertThatThrownBy(() -> WalletPolicy.credit(BASE, 0))
                .isInstanceOf(IllegalArgumentException.class);
        assertThatThrownBy(() -> WalletPolicy.withdraw(BASE, -5))
                .isInstanceOf(IllegalArgumentException.class);
    }

    @Test
    void full_lifecycle_deposit_reserve_settle_withdraw() {
        // Start: 0
        WalletBalance w = new WalletBalance(1, "USD", 0, 0);

        // Deposit 1,000,000
        w = WalletPolicy.credit(w, 1_000_000);
        assertThat(w.available()).isEqualTo(1_000_000);

        // Reserve 500,000 for a buy order
        w = WalletPolicy.reserve(w, 500_000);
        assertThat(w.available()).isEqualTo(500_000);
        assertThat(w.reserved()).isEqualTo(500_000);

        // Settle 300,000 (partial fill)
        w = WalletPolicy.settleDebit(w, 300_000);
        assertThat(w.available()).isEqualTo(500_000);
        assertThat(w.reserved()).isEqualTo(200_000);

        // Release remaining 200,000 (order cancelled)
        w = WalletPolicy.release(w, 200_000);
        assertThat(w.available()).isEqualTo(700_000);
        assertThat(w.reserved()).isEqualTo(0);

        // Withdraw 100,000
        w = WalletPolicy.withdraw(w, 100_000);
        assertThat(w.available()).isEqualTo(600_000);
    }
}
