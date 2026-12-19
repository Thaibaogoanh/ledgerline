package dev.ledgerline;

import dev.ledgerline.ledger.Execution;
import java.util.Random;

/**
 * Random executions for simulations and for the publisher of a deployment.
 *
 * <p>{@link #fromSeed} is deterministic: the same seed gives the same
 * executions, ids included. A publisher that crashes and is started again
 * publishes the same ids, which the ledger settles once (the id is its
 * idempotency key), so "every execution has exactly one journal entry" can
 * be checked after any number of restarts.
 */
final class Executions {
    private Executions() {}

    /** The i-th execution of a run whose ids start at base. */
    static Execution random(Random rnd, long base, int i, int accounts) {
        long buyer = 1 + rnd.nextInt(accounts);
        long seller = 1 + rnd.nextInt(accounts);
        return new Execution(base + i, i, 2L * i, 2L * i + 1, buyer, seller, "ACME",
                9_000 + rnd.nextInt(2_000), 1 + rnd.nextInt(20));
    }

    /** Ids of seed s start at s * 10^9: seeds 1..9_000_000 never share an id. */
    static long base(long seed) {
        if (seed < 1 || seed > 9_000_000) {
            throw new IllegalArgumentException("--seed must be 1..9000000");
        }
        return seed * 1_000_000_000L;
    }

    /** The executions of a seed, in order. */
    static Execution[] fromSeed(long seed, int trades, int accounts) {
        if (trades < 0 || trades > 1_000_000_000 || accounts < 1) {
            throw new IllegalArgumentException("--trades must be 0..10^9 and --accounts at least 1");
        }
        Random rnd = new Random(seed);
        long base = base(seed);
        Execution[] out = new Execution[trades];
        for (int i = 0; i < trades; i++) {
            out[i] = random(rnd, base, i, accounts);
        }
        return out;
    }
}
