package dev.ledgerline.ledger;

import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;

/**
 * One line of a journal entry: {@code amount} of {@code asset} moves into
 * (positive) or out of (negative) {@code account}. The postings of one entry
 * sum to zero per asset; that is what "double-entry" means, and it is the
 * invariant the tests check after every scenario.
 */
public record Posting(String account, String asset, long amount) {

    public static final String QUOTE = "USD";
    public static final String FEES = "house:fees";
    /** Counterparty of deposits and withdrawals: money entering or leaving the system. */
    public static final String EXTERNAL = "external";

    public static String account(long id) {
        return "acct:" + id;
    }

    /** Fee in basis points of notional, rounded down (in the house's disfavour). */
    public static long fee(long notional, int feeBps) {
        return Math.multiplyExact(notional, (long) feeBps) / 10_000;
    }

    /**
     * The five legs of a trade, e.g. buy 5 ACME at 100.00 USD with 10 bps fees:
     * <pre>
     *   acct:buyer   USD   -(50000 + 50)
     *   acct:seller  USD   +(50000 - 50)
     *   house:fees   USD   +100
     *   acct:buyer   ACME  +5
     *   acct:seller  ACME  -5
     * </pre>
     * Sorted by (account, asset) so every transaction touches balance rows in
     * the same global order: on PostgreSQL that prevents deadlocks between two
     * settlements that share accounts.
     */
    public static List<Posting> forTrade(Execution e, int feeBps) {
        long notional = e.notional();
        long fee = fee(notional, feeBps);
        String buyer = account(e.buyAccountId());
        String seller = account(e.sellAccountId());
        List<Posting> legs = new ArrayList<>(5);
        legs.add(new Posting(buyer, QUOTE, -Math.addExact(notional, fee)));
        legs.add(new Posting(seller, QUOTE, Math.subtractExact(notional, fee)));
        if (fee > 0) {
            legs.add(new Posting(FEES, QUOTE, Math.multiplyExact(fee, 2L)));
        }
        legs.add(new Posting(buyer, e.symbol(), e.quantity()));
        legs.add(new Posting(seller, e.symbol(), -e.quantity()));
        legs.sort(Comparator.comparing((Posting p) -> p.account()).thenComparing(p -> p.asset()));
        return legs;
    }
}
