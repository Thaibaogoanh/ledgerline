package dev.ledgerline.ledger;

import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ThreadLocalRandom;

/**
 * Double-entry ledger over plain JDBC. The same SQL runs on loopdb and on
 * PostgreSQL: only INT/TEXT columns, composite primary keys,
 * {@code ON CONFLICT DO NOTHING}, and SERIALIZABLE transactions (loopdb has
 * no other level; on PostgreSQL we ask for it explicitly).
 *
 * <h2>Why each piece is there</h2>
 * <ul>
 *   <li><b>ledger_journal.event_id PRIMARY KEY</b>: the idempotency key. The
 *       first statement that writes is {@code INSERT ... ON CONFLICT DO
 *       NOTHING}; 0 rows means "already applied", so redelivered events
 *       (at-least-once bus, retried commits) change nothing.</li>
 *   <li><b>ledger_postings</b>: the immutable record. Balances can always be
 *       recomputed from it; {@link #checkInvariants()} does exactly that.</li>
 *   <li><b>ledger_balances</b>: a cache of SUM(postings) per account and asset,
 *       updated in the same transaction, so a balance check is one key lookup
 *       instead of a scan.</li>
 *   <li><b>Retry on 40001</b>: read-check-write ("is the balance enough? then
 *       debit") is only safe under SERIALIZABLE. The database detects the
 *       conflict and aborts one transaction with SQLSTATE 40001; we rerun it
 *       against the new state.</li>
 * </ul>
 *
 * <p>Not thread-safe: one Ledger = one connection = one thread. Run several
 * Ledger objects for concurrency; the database serializes them.
 */
public final class Ledger implements AutoCloseable {

    public enum Outcome { APPLIED, DUPLICATE, REJECTED }

    private static final String[] SCHEMA = {
        """
        CREATE TABLE IF NOT EXISTS ledger_journal (
            event_id   TEXT PRIMARY KEY,
            kind       TEXT NOT NULL,
            detail     TEXT NOT NULL,
            created_ms BIGINT NOT NULL)""",
        """
        CREATE TABLE IF NOT EXISTS ledger_postings (
            event_id TEXT NOT NULL,
            seq      INT NOT NULL,
            account  TEXT NOT NULL,
            asset    TEXT NOT NULL,
            amount   BIGINT NOT NULL,
            PRIMARY KEY (event_id, seq))""",
        """
        CREATE TABLE IF NOT EXISTS ledger_balances (
            account TEXT NOT NULL,
            asset   TEXT NOT NULL,
            balance BIGINT NOT NULL,
            PRIMARY KEY (account, asset))""",
    };

    private static final String[] TABLES = {"ledger_journal", "ledger_postings", "ledger_balances"};

    private final String url;
    private final Properties props;
    private final int feeBps;
    private final int maxAttempts;
    private Connection conn;
    private long retries;

    public Ledger(String jdbcUrl, Properties props, int feeBps, int maxAttempts) {
        this.url = jdbcUrl;
        this.props = props;
        this.feeBps = feeBps;
        this.maxAttempts = maxAttempts;
    }

    public Ledger(String jdbcUrl) {
        this(jdbcUrl, new Properties(), 10, 30);
    }

    /** Creates the tables if missing. DDL is transactional on both databases. */
    public void migrate() {
        inTx(c -> {
            try (Statement s = c.createStatement()) {
                for (String ddl : SCHEMA) {
                    s.execute(ddl);
                }
            }
            return null;
        });
    }

    /**
     * {@link #migrate()} for an account that may not create tables, such as
     * the settlement worker under {@link #grantWorker}: if CREATE is refused
     * (42501) but the owner already made the tables and they are readable,
     * carry on. Both databases check CREATE before IF NOT EXISTS (PostgreSQL
     * 17: "permission denied for schema public" for existing and missing
     * tables alike), so the refusal does not reveal which tables exist.
     */
    public void ensureSchema() {
        try {
            migrate();
        } catch (LedgerException e) {
            if (!(e.getCause() instanceof SQLException s) || !"42501".equals(s.getSQLState())) {
                throw e;
            }
            inTx(c -> {
                try (Statement st = c.createStatement()) {
                    for (String t : TABLES) {
                        st.executeQuery("SELECT 1 FROM " + t + " LIMIT 1").close();
                    }
                }
                return null;
            });
        }
    }

    /**
     * Least privilege for the settlement worker; run as the tables' owner.
     * The worker may append journal entries and postings and move balances.
     * It may not rewrite or delete history (no UPDATE or DELETE on the
     * journal and postings), delete balances, or change the schema: a stolen
     * worker password cannot erase what was settled. Same SQL on PostgreSQL.
     */
    public void grantWorker(String user) {
        // Interpolated into SQL, so a strict shape. Lower case: PostgreSQL
        // folds unquoted names, loopdb account names are case-sensitive.
        if (!user.matches("[a-z_][a-z0-9_]{0,62}")) {
            throw new IllegalArgumentException("worker account must match [a-z_][a-z0-9_]*: " + user);
        }
        inTx(c -> {
            try (Statement st = c.createStatement()) {
                st.execute("GRANT SELECT, INSERT ON ledger_journal, ledger_postings TO " + user);
                st.execute("GRANT SELECT, INSERT, UPDATE ON ledger_balances TO " + user);
            }
            return null;
        });
    }

    // ------------------------------------------------------------ commands

    /**
     * One journal entry to write: an idempotency key, a kind, a description
     * and its legs. Built (and validated: overflow, sign) BEFORE any
     * transaction starts, so a bad event never aborts a batch half-way.
     */
    public record Command(String eventId, String kind, String detail, List<Posting> legs) {

        /** Money enters from outside: external -amount, account +amount. */
        public static Command deposit(String eventId, long accountId, String asset, long amount) {
            if (amount <= 0) {
                throw new IllegalArgumentException("deposit must be positive");
            }
            return new Command(eventId, "DEPOSIT", asset + " " + amount + " -> " + accountId, List.of(
                    new Posting(Posting.EXTERNAL, asset, -amount),
                    new Posting(Posting.account(accountId), asset, amount)));
        }

        /** Settles one execution. Throws ArithmeticException if price x qty overflows. */
        public static Command trade(Execution e, int feeBps) {
            String detail = e.symbol() + " " + e.quantity() + "@" + e.price()
                    + " buy=" + e.buyAccountId() + " sell=" + e.sellAccountId();
            return new Command(e.eventId(), "TRADE", detail, Posting.forTrade(e, feeBps));
        }

        /** An event that can never be applied, recorded so the consumer can move on. */
        public static Command poison(String eventId, String reason) {
            return new Command(eventId, "POISON", truncate(reason, 500), List.of());
        }
    }

    public Outcome deposit(String eventId, long accountId, String asset, long amount) {
        return apply(Command.deposit(eventId, accountId, asset, amount));
    }

    public Outcome settle(Execution e) {
        return apply(Command.trade(e, feeBps));
    }

    public Outcome recordPoison(String eventId, String reason) {
        return apply(Command.poison(eventId, reason));
    }

    public int feeBps() {
        return feeBps;
    }

    /** One command, one transaction. */
    public Outcome apply(Command cmd) {
        return inTx(c -> {
            try (Stmts s = new Stmts(c)) {
                Outcome o = applyIn(s, cmd);
                if (o == Outcome.DUPLICATE) {
                    c.rollback();  // nothing written; release the writer now
                }
                return o;
            }
        });
    }

    /**
     * Several commands, ONE transaction, applied in list order (each sees the
     * balances left by the previous ones). One commit = one fsync for the
     * whole batch instead of one per command. All or nothing: if the
     * transaction is retried, every command is re-evaluated from scratch.
     */
    public List<Outcome> applyAll(List<Command> cmds) {
        if (cmds.isEmpty()) {
            return List.of();
        }
        return inTx(c -> {
            List<Outcome> out = new ArrayList<>(cmds.size());
            try (Stmts s = new Stmts(c)) {
                for (Command cmd : cmds) {
                    out.add(applyIn(s, cmd));
                }
            }
            return out;
        });
    }

    /** The prepared statements of one transaction (prepared once, reused per command). */
    private static final class Stmts implements AutoCloseable {
        final Connection c;
        final PreparedStatement balance;
        final PreparedStatement journal;
        final PreparedStatement post;
        final PreparedStatement init;
        final PreparedStatement upd;

        Stmts(Connection c) throws SQLException {
            this.c = c;
            balance = c.prepareStatement("SELECT balance FROM ledger_balances WHERE account = ? AND asset = ?");
            journal = c.prepareStatement("INSERT INTO ledger_journal (event_id, kind, detail, created_ms) "
                    + "VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING");
            post = c.prepareStatement(
                    "INSERT INTO ledger_postings (event_id, seq, account, asset, amount) VALUES (?, ?, ?, ?, ?)");
            init = c.prepareStatement(
                    "INSERT INTO ledger_balances (account, asset, balance) VALUES (?, ?, 0) ON CONFLICT DO NOTHING");
            upd = c.prepareStatement("UPDATE ledger_balances SET balance = balance + ? WHERE account = ? AND asset = ?");
        }

        @Override
        public void close() throws SQLException {
            for (PreparedStatement p : new PreparedStatement[] {balance, journal, post, init, upd}) {
                p.close();
            }
        }
    }

    private static Outcome applyIn(Stmts s, Command cmd) throws SQLException {
        // 1. Funds check on the net effect per (account, asset). Reads first,
        //    then writes: under SERIALIZABLE the database aborts us (40001)
        //    if another transaction changed these rows meanwhile.
        String rejectReason = null;
        for (Map.Entry<String, Long> net : netByAccountAsset(cmd.legs()).entrySet()) {
            String[] aa = net.getKey().split("\u0000", 2);
            if (net.getValue() >= 0 || !aa[0].startsWith("acct:")) {
                continue;  // credits and house/external accounts need no funds
            }
            long have = balance(s.balance, aa[0], aa[1]);
            if (have + net.getValue() < 0) {
                rejectReason = "insufficient " + aa[1] + " in " + aa[0]
                        + ": have " + have + ", need " + (-net.getValue());
                break;
            }
        }
        String kind = rejectReason == null ? cmd.kind() : "REJECTED";
        String detail = rejectReason == null ? cmd.detail() : cmd.detail() + " | " + rejectReason;

        // 2. Idempotency gate: the first write. 0 rows = seen before.
        s.journal.setString(1, cmd.eventId());
        s.journal.setString(2, kind);
        s.journal.setString(3, truncate(detail, 500));
        s.journal.setLong(4, System.currentTimeMillis());
        if (s.journal.executeUpdate() == 0) {
            return Outcome.DUPLICATE;
        }
        if (rejectReason != null || cmd.legs().isEmpty()) {
            return rejectReason != null ? Outcome.REJECTED : Outcome.APPLIED;  // journal row only
        }

        // 3. Postings (immutable) and balances (derived). JDBC batches: pgjdbc
        //    sends all Bind/Execute messages of a batch and ONE Sync, so the
        //    5 legs cost one network round trip per statement kind, not five.
        int seq = 0;
        for (Posting p : cmd.legs()) {
            s.post.setString(1, cmd.eventId());
            s.post.setInt(2, seq++);
            s.post.setString(3, p.account());
            s.post.setString(4, p.asset());
            s.post.setLong(5, p.amount());
            s.post.addBatch();
            s.init.setString(1, p.account());
            s.init.setString(2, p.asset());
            s.init.addBatch();
            s.upd.setLong(1, p.amount());
            s.upd.setString(2, p.account());
            s.upd.setString(3, p.asset());
            s.upd.addBatch();
        }
        s.post.executeBatch();
        s.init.executeBatch();  // balance rows exist before the updates run
        for (int n : s.upd.executeBatch()) {
            if (n != 1) {
                throw new SQLException("balance row missing during update", "XX000");
            }
        }
        return Outcome.APPLIED;
    }

    // --------------------------------------------------------------- reads

    public long balance(long accountId, String asset) {
        return inTx(c -> balance(c, Posting.account(accountId), asset));
    }

    public long balance(String account, String asset) {
        return inTx(c -> balance(c, account, asset));
    }

    private static long balance(Connection c, String account, String asset) throws SQLException {
        try (PreparedStatement ps = c.prepareStatement(
                "SELECT balance FROM ledger_balances WHERE account = ? AND asset = ?")) {
            return balance(ps, account, asset);
        }
    }

    private static long balance(PreparedStatement ps, String account, String asset) throws SQLException {
        ps.setString(1, account);
        ps.setString(2, asset);
        try (ResultSet rs = ps.executeQuery()) {
            return rs.next() ? rs.getLong(1) : 0;
        }
    }

    public long journalCount(String kind) {
        return inTx(c -> {
            try (PreparedStatement ps = c.prepareStatement("SELECT COUNT(*) FROM ledger_journal WHERE kind = ?")) {
                ps.setString(1, kind);
                try (ResultSet rs = ps.executeQuery()) {
                    rs.next();
                    return rs.getLong(1);
                }
            }
        });
    }

    /**
     * Recomputes everything from the postings, in one snapshot:
     * <ol>
     *   <li>per asset, postings sum to 0 (nothing created or destroyed);</li>
     *   <li>every cached balance equals SUM(postings) of its account/asset;</li>
     *   <li>no customer balance is negative;</li>
     *   <li>no posting without its journal row (no half-written entry).</li>
     * </ol>
     * Returns the list of violations; empty means consistent.
     */
    public List<String> checkInvariants() {
        return inTx(c -> {
            List<String> bad = new ArrayList<>();
            try (Statement s = c.createStatement()) {
                try (ResultSet rs = s.executeQuery(
                        "SELECT asset, SUM(amount) FROM ledger_postings GROUP BY asset")) {
                    while (rs.next()) {
                        if (rs.getLong(2) != 0) {
                            bad.add("asset " + rs.getString(1) + " sums to " + rs.getLong(2));
                        }
                    }
                }
                Map<String, Long> fromPostings = new HashMap<>();
                try (ResultSet rs = s.executeQuery(
                        "SELECT account, asset, SUM(amount) FROM ledger_postings GROUP BY account, asset")) {
                    while (rs.next()) {
                        fromPostings.put(rs.getString(1) + "/" + rs.getString(2), rs.getLong(3));
                    }
                }
                try (ResultSet rs = s.executeQuery("SELECT account, asset, balance FROM ledger_balances")) {
                    while (rs.next()) {
                        String k = rs.getString(1) + "/" + rs.getString(2);
                        long cached = rs.getLong(3);
                        long truth = fromPostings.getOrDefault(k, 0L);
                        if (cached != truth) {
                            bad.add("balance " + k + " = " + cached + " but postings say " + truth);
                        }
                        if (rs.getString(1).startsWith("acct:") && cached < 0) {
                            bad.add("negative customer balance " + k + " = " + cached);
                        }
                        fromPostings.remove(k);
                    }
                }
                fromPostings.forEach((k, v) -> {
                    if (v != 0) {
                        bad.add("postings for " + k + " have no balance row");
                    }
                });
                try (ResultSet rs = s.executeQuery(
                        "SELECT COUNT(*) FROM ledger_postings p LEFT JOIN ledger_journal j "
                                + "ON j.event_id = p.event_id WHERE j.event_id IS NULL")) {
                    rs.next();
                    if (rs.getLong(1) != 0) {
                        bad.add(rs.getLong(1) + " postings without a journal row");
                    }
                }
            }
            return bad;
        });
    }

    /** How many times a transaction was rerun (serialization failure, lost connection). */
    public long retries() {
        return retries;
    }

    @Override
    public void close() {
        dropConnection();
    }

    // -------------------------------------------------------- transactions

    @FunctionalInterface
    private interface Work<T> {
        T run(Connection c) throws SQLException;
    }

    /**
     * Runs {@code work} in one transaction and commits. Retries when the
     * failure is transient:
     * <ul>
     *   <li>40001 serialization_failure, 40P01 deadlock: rerun on fresh data;</li>
     *   <li>55P03 lock_not_available (loopdb writer busy past its wait);</li>
     *   <li>08xxx connection errors, 57P01 server shutdown: reconnect, rerun.</li>
     * </ul>
     * A failed COMMIT is ambiguous (did it reach the disk before the socket
     * died?). Rerunning is still safe because every command starts with the
     * idempotency gate: if the first attempt did commit, the rerun returns
     * DUPLICATE and writes nothing.
     */
    private <T> T inTx(Work<T> work) {
        SQLException last = null;
        for (int attempt = 1; attempt <= maxAttempts; attempt++) {
            try {
                Connection c = connection();
                T result = work.run(c);
                c.commit();
                return result;
            } catch (SQLException e) {
                last = e;
                String state = e.getSQLState() == null ? "" : e.getSQLState();
                boolean connectionLost = state.startsWith("08") || state.equals("57P01")
                        || state.equals("25P03") || isClosed();
                if (connectionLost) {
                    dropConnection();
                } else {
                    rollbackQuietly();
                }
                boolean transient_ = connectionLost || state.equals("40001")
                        || state.equals("40P01") || state.equals("55P03");
                if (!transient_ || attempt == maxAttempts) {
                    break;
                }
                retries++;
                backoff(attempt, connectionLost);
            }
        }
        throw new LedgerException("ledger transaction failed: " + (last == null ? "?" : last.getMessage()), last);
    }

    private Connection connection() throws SQLException {
        if (conn == null) {
            Connection c = DriverManager.getConnection(url, props);
            c.setAutoCommit(false);
            // loopdb is always SERIALIZABLE; PostgreSQL defaults to READ
            // COMMITTED, where "check balance then debit" can overdraw.
            c.setTransactionIsolation(Connection.TRANSACTION_SERIALIZABLE);
            conn = c;
        }
        return conn;
    }

    private boolean isClosed() {
        try {
            return conn == null || conn.isClosed();
        } catch (SQLException e) {
            return true;
        }
    }

    private void rollbackQuietly() {
        try {
            if (conn != null) {
                conn.rollback();
            }
        } catch (SQLException e) {
            dropConnection();
        }
    }

    private void dropConnection() {
        if (conn != null) {
            try {
                conn.close();
            } catch (SQLException ignored) {
                // already broken
            }
            conn = null;
        }
    }

    /** Exponential backoff with full jitter: spreads retrying writers apart. */
    private static void backoff(int attempt, boolean connectionLost) {
        long capMs = connectionLost ? 2_000 : 50;
        long baseMs = connectionLost ? 50 : 1;
        long ceiling = Math.min(capMs, baseMs << Math.min(attempt, 16));
        try {
            Thread.sleep(ThreadLocalRandom.current().nextLong(ceiling + 1));
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static Map<String, Long> netByAccountAsset(List<Posting> legs) {
        Map<String, Long> net = new LinkedHashMap<>();
        for (Posting p : legs) {
            net.merge(p.account() + "\u0000" + p.asset(), p.amount(), Math::addExact);
        }
        return net;
    }

    private static String truncate(String s, int max) {
        return s.length() <= max ? s : s.substring(0, max);
    }
}
