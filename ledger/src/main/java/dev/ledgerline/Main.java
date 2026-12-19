package dev.ledgerline;

import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.EventBuses;
import dev.ledgerline.ledger.Execution;
import dev.ledgerline.ledger.ExecutionCodec;
import dev.ledgerline.ledger.Ledger;
import dev.ledgerline.ledger.Posting;
import dev.ledgerline.settlement.SettlementWorker;
import java.time.Duration;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Properties;
import java.util.Random;

/**
 * Command line:
 * <pre>
 *   settle   --bus URI --db JDBC_URL [--group ledger] [--topic trading-executions]
 *            run the settlement worker until Ctrl+C
 *   publish  --bus URI [--topic trading-executions] [--accounts 20] [--trades 2000] [--seed 1]
 *            [--rate PER_SECOND] [--give-up-after SECONDS]
 *            publish the seed's executions and stop (ids fixed by the seed:
 *            publishing again after a crash repeats the same ids); each one is
 *            resent until the broker acknowledges it (see Publisher)
 *   simulate --bus URI --db JDBC_URL [--accounts 20] [--trades 2000] [--seed 1]
 *            [--batch 100] [--tx per-batch|per-record]
 *            deposit, publish random executions, settle them, check invariants
 *   fund     --db JDBC_URL --accounts 1-4 [--usd 1000000] [--asset ACME:1000]
 *            idempotent deposits (same arguments twice = no change), for a live demo
 *   report   --db JDBC_URL --accounts 1-4 [--asset ACME] [--expect N]
 *            balances, journal counts, invariants (exit 1 if violated, or if
 *            TRADE + REJECTED entries are not exactly N)
 *   migrate  --db JDBC_URL [--grant-worker USER]
 *            create the tables (as their future owner); optionally give USER
 *            only what the settlement worker needs (see Ledger#grantWorker)
 * </pre>
 * The database account comes from PGUSER and PGPASSWORD_FILE (or
 * PGPASSWORD), as for psql: a password on the command line or in the URL
 * would show in the process list.
 * Example: {@code simulate --bus loopmq://127.0.0.1:9092 --db jdbc:postgresql://127.0.0.1:5433/ledger}
 */
public final class Main {
    private Main() {}

    public static void main(String[] args) {
        if (args.length == 0) {
            usage();
        }
        Map<String, String> o = new HashMap<>(Map.of(
                "group", "ledger", "topic", "trading-executions",
                "accounts", "20", "trades", "2000", "seed", "1", "batch", "100", "tx", "per-batch"));
        for (int i = 1; i < args.length; i += 2) {
            if (!args[i].startsWith("--") || i + 1 >= args.length) {
                usage();
            }
            o.put(args[i].substring(2), args[i + 1]);
        }
        String db = o.get("db");
        if (db != null && db.toLowerCase(Locale.ROOT).contains("password=")) {
            System.err.println("error: put the password in PGPASSWORD, not in the URL "
                    + "(command lines are visible to other users of the machine)");
            System.exit(2);
        }
        boolean needsBus = args[0].equals("settle") || args[0].equals("simulate") || args[0].equals("publish");
        boolean needsDb = !args[0].equals("publish");
        if ((needsDb && !o.containsKey("db")) || (needsBus && !o.containsKey("bus"))) {
            usage();
        }
        switch (args[0]) {
            case "settle" -> settle(o);
            case "simulate" -> simulate(o);
            case "publish" -> publish(o);
            case "fund" -> fund(o);
            case "report" -> report(o);
            case "migrate" -> migrate(o);
            default -> usage();
        }
    }

    private static void settle(Map<String, String> o) {
        try (EventBus bus = EventBuses.open(o.get("bus"));
             Ledger ledger = open(o)) {
            ledger.ensureSchema();
            SettlementWorker w = new SettlementWorker(bus, ledger, o.get("group"), o.get("topic"),
                    Integer.parseInt(o.get("batch")));
            Runtime.getRuntime().addShutdownHook(new Thread(w::stop));
            System.out.println("settling " + o.get("topic") + " from " + bus.name() + " into " + o.get("db"));
            Thread progress = new Thread(() -> {
                while (true) {
                    try {
                        Thread.sleep(2_000);
                    } catch (InterruptedException e) {
                        return;
                    }
                    // Racy read of plain counters: fine for a progress line.
                    System.out.println("stats " + w.stats());
                }
            }, "settle-progress");
            progress.setDaemon(true);
            progress.start();
            w.runResilient(Duration.ofMillis(500));
            System.out.println(w.stats());
        }
    }

    private static void publish(Map<String, String> o) {
        long seed = Long.parseLong(o.get("seed"));
        Execution[] all = Executions.fromSeed(seed, Integer.parseInt(o.get("trades")), Integer.parseInt(o.get("accounts")));
        int rate = Integer.parseInt(o.getOrDefault("rate", "0"));
        long giveUp = Duration.ofSeconds(Long.parseLong(o.getOrDefault("give-up-after", "120"))).toNanos();
        long t0 = System.nanoTime();
        Publisher.Result r;
        try {
            r = Publisher.publishAll(() -> EventBuses.open(o.get("bus")), o.get("topic"), all, rate, giveUp,
                    Publisher.SYSTEM);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException("interrupted", e);
        }
        System.out.printf("published %d executions of seed %d to %s on %s in %.0f ms (%d retries)%n",
                r.published(), seed, o.get("topic"), o.get("bus"), (System.nanoTime() - t0) / 1e6, r.retries());
    }

    private static void simulate(Map<String, String> o) {
        int accounts = Integer.parseInt(o.get("accounts"));
        int trades = Integer.parseInt(o.get("trades"));
        Random rnd = new Random(Long.parseLong(o.get("seed")));
        String runId = Long.toString(System.currentTimeMillis(), 36);
        String topic = o.get("topic") + "-" + runId;
        try (EventBus bus = EventBuses.open(o.get("bus"));
             Ledger ledger = open(o)) {
            ledger.ensureSchema();
            for (int a = 1; a <= accounts; a++) {
                ledger.deposit("dep:" + runId + ":usd:" + a, a, Posting.QUOTE, 10_000_000);
                ledger.deposit("dep:" + runId + ":acme:" + a, a, "ACME", 1_000);
            }
            long t0 = System.nanoTime();
            long base = Long.parseLong(runId, 36) * 1_000_000;
            for (int i = 0; i < trades; i++) {
                Execution e = Executions.random(rnd, base, i, accounts);
                bus.publish(topic, Long.toString(e.executionId()), ExecutionCodec.encode(e));
            }
            long t1 = System.nanoTime();
            try (SettlementWorker w = new SettlementWorker(bus, ledger, "sim-" + runId, topic,
                    Integer.parseInt(o.get("batch")))) {
                w.transactionPerBatch(!o.get("tx").equals("per-record"));
                w.runUntilIdle(Duration.ofMillis(200), Duration.ofSeconds(2));
                long t2 = System.nanoTime();
                List<String> bad = ledger.checkInvariants();
                System.out.printf("bus=%s published %d in %.0f ms (%.0f/s)%n", bus.name(), trades,
                        (t1 - t0) / 1e6, trades / ((t1 - t0) / 1e9));
                double busyS = (t2 - t1) / 1e9 - 2.0;  // minus the idle wait that ends the run
                System.out.printf("settled (%s, batch %s): %s in %.0f ms (%.0f/s), retries=%d%n",
                        o.get("tx"), o.get("batch"), w.stats(), busyS * 1e3, w.stats().total() / busyS,
                        ledger.retries());
                System.out.println(bad.isEmpty() ? "invariants: OK" : "invariants VIOLATED: " + bad);
                if (!bad.isEmpty()) {
                    System.exit(1);
                }
            }
        }
    }

    /** The ledger as the account in PGUSER / PGPASSWORD (none: the driver's default). */
    private static Ledger open(Map<String, String> o) {
        Properties p;
        try {
            p = Credentials.from(System.getenv());
        } catch (java.io.IOException | IllegalArgumentException e) {
            System.err.println("error: database account: " + e.getMessage());
            System.exit(2);
            return null;
        }
        return new Ledger(o.get("db"), p, 10, 30);
    }

    private static void migrate(Map<String, String> o) {
        try (Ledger ledger = open(o)) {
            ledger.migrate();
            String worker = o.get("grant-worker");
            if (worker != null) {
                ledger.grantWorker(worker);
            }
            System.out.println("schema ready" + (worker == null ? "" : "; worker account: " + worker));
        }
    }

    /** "3-6" -> [3, 6]; "4" -> [4, 4]. */
    private static long[] range(String s) {
        String[] p = s.split("-", 2);
        long lo = Long.parseLong(p[0].trim());
        return new long[] {lo, p.length == 2 ? Long.parseLong(p[1].trim()) : lo};
    }

    private static void fund(Map<String, String> o) {
        long[] r = range(o.get("accounts"));
        long usd = Long.parseLong(o.getOrDefault("usd", "1000000"));
        String[] asset = o.getOrDefault("asset", "ACME:1000").split(":", 2);
        try (Ledger ledger = open(o)) {
            ledger.ensureSchema();
            for (long a = r[0]; a <= r[1]; a++) {
                // The key names the amount: re-running is a no-op, a different amount is a new deposit.
                ledger.deposit("fund:" + a + ":" + Posting.QUOTE + ":" + usd, a, Posting.QUOTE, usd);
                ledger.deposit("fund:" + a + ":" + asset[0] + ":" + asset[1], a, asset[0], Long.parseLong(asset[1]));
            }
            System.out.printf("funded accounts %d..%d with %d %s and %s %s%n",
                    r[0], r[1], usd, Posting.QUOTE, asset[1], asset[0]);
        }
    }

    private static void report(Map<String, String> o) {
        long[] r = range(o.get("accounts"));
        String asset = o.getOrDefault("asset", "ACME");
        try (Ledger ledger = open(o)) {
            System.out.printf("%-8s %14s %10s%n", "account", Posting.QUOTE, asset);
            for (long a = r[0]; a <= r[1]; a++) {
                System.out.printf("%-8d %14d %10d%n", a, ledger.balance(a, Posting.QUOTE), ledger.balance(a, asset));
            }
            long trade = ledger.journalCount("TRADE");
            long rejected = ledger.journalCount("REJECTED");
            System.out.printf("journal: TRADE=%d REJECTED=%d%n", trade, rejected);
            List<String> bad = new java.util.ArrayList<>(ledger.checkInvariants());
            String expect = o.get("expect");
            if (expect != null && trade + rejected != Long.parseLong(expect)) {
                bad.add("expected " + expect + " executions settled, found " + (trade + rejected));
            }
            System.out.println(bad.isEmpty() ? "invariants: OK" : "invariants VIOLATED: " + bad);
            if (!bad.isEmpty()) {
                System.exit(1);
            }
        }
    }

    private static void usage() {
        System.err.println("usage: publish --bus loopmq://h:p|kafka://h:p [--topic T] [--accounts N] [--trades N] [--seed S] [--rate N] [--give-up-after S]\n"
                + "       (settle|simulate) --bus inmemory:|loopmq://h:p|kafka://h:p "
                + "--db jdbc:postgresql://h:p/db [--group G] [--topic T] [--accounts N] [--trades N] [--seed S]\n"
                + "       fund --db URL --accounts 1-4 [--usd N] [--asset SYM:N]\n"
                + "       report --db URL --accounts 1-4 [--asset SYM] [--expect N]\n"
                + "       migrate --db URL [--grant-worker USER]\n"
                + "account: PGUSER and PGPASSWORD_FILE (or PGPASSWORD) environment variables");
        System.exit(2);
    }
}
