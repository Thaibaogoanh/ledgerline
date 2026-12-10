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
import java.util.Map;
import java.util.Random;

/**
 * Command line:
 * <pre>
 *   settle   --bus URI --db JDBC_URL [--group ledger] [--topic trading-executions]
 *            run the settlement worker until Ctrl+C
 *   simulate --bus URI --db JDBC_URL [--accounts 20] [--trades 2000] [--seed 1]
 *            [--batch 100] [--tx per-batch|per-record]
 *            deposit, publish random executions, settle them, check invariants
 *   fund     --db JDBC_URL --accounts 1-4 [--usd 1000000] [--asset ACME:1000]
 *            idempotent deposits (same arguments twice = no change), for a live demo
 *   report   --db JDBC_URL --accounts 1-4 [--asset ACME]
 *            balances, journal counts, invariants (exit 1 if violated)
 * </pre>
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
        boolean needsBus = args[0].equals("settle") || args[0].equals("simulate");
        if (!o.containsKey("db") || (needsBus && !o.containsKey("bus"))) {
            usage();
        }
        switch (args[0]) {
            case "settle" -> settle(o);
            case "simulate" -> simulate(o);
            case "fund" -> fund(o);
            case "report" -> report(o);
            default -> usage();
        }
    }

    private static void settle(Map<String, String> o) {
        try (EventBus bus = EventBuses.open(o.get("bus"));
             Ledger ledger = new Ledger(o.get("db"))) {
            ledger.migrate();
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

    private static void simulate(Map<String, String> o) {
        int accounts = Integer.parseInt(o.get("accounts"));
        int trades = Integer.parseInt(o.get("trades"));
        Random rnd = new Random(Long.parseLong(o.get("seed")));
        String runId = Long.toString(System.currentTimeMillis(), 36);
        String topic = o.get("topic") + "-" + runId;
        try (EventBus bus = EventBuses.open(o.get("bus"));
             Ledger ledger = new Ledger(o.get("db"))) {
            ledger.migrate();
            for (int a = 1; a <= accounts; a++) {
                ledger.deposit("dep:" + runId + ":usd:" + a, a, Posting.QUOTE, 10_000_000);
                ledger.deposit("dep:" + runId + ":acme:" + a, a, "ACME", 1_000);
            }
            long t0 = System.nanoTime();
            long base = Long.parseLong(runId, 36) * 1_000_000;
            for (int i = 0; i < trades; i++) {
                long buyer = 1 + rnd.nextInt(accounts);
                long seller = 1 + rnd.nextInt(accounts);
                Execution e = new Execution(base + i, i, 2L * i, 2L * i + 1, buyer, seller, "ACME",
                        9_000 + rnd.nextInt(2_000), 1 + rnd.nextInt(20));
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
        try (Ledger ledger = new Ledger(o.get("db"))) {
            ledger.migrate();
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
        try (Ledger ledger = new Ledger(o.get("db"))) {
            System.out.printf("%-8s %14s %10s%n", "account", Posting.QUOTE, asset);
            for (long a = r[0]; a <= r[1]; a++) {
                System.out.printf("%-8d %14d %10d%n", a, ledger.balance(a, Posting.QUOTE), ledger.balance(a, asset));
            }
            System.out.printf("journal: TRADE=%d REJECTED=%d%n",
                    ledger.journalCount("TRADE"), ledger.journalCount("REJECTED"));
            List<String> bad = ledger.checkInvariants();
            System.out.println(bad.isEmpty() ? "invariants: OK" : "invariants VIOLATED: " + bad);
            if (!bad.isEmpty()) {
                System.exit(1);
            }
        }
    }

    private static void usage() {
        System.err.println("usage: (settle|simulate) --bus inmemory:|loopmq://h:p|kafka://h:p "
                + "--db jdbc:postgresql://h:p/db [--group G] [--topic T] [--accounts N] [--trades N] [--seed S]\n"
                + "       fund --db URL --accounts 1-4 [--usd N] [--asset SYM:N]\n"
                + "       report --db URL --accounts 1-4 [--asset SYM]");
        System.exit(2);
    }
}
