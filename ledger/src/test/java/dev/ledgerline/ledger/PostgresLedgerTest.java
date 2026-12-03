package dev.ledgerline.ledger;

import dev.ledgerline.testsupport.ServerProcess;
import java.util.Properties;
import org.junit.jupiter.api.BeforeAll;

/**
 * The same ledger contract on real PostgreSQL, to prove the SQL is portable
 * and that loopdb is not hiding a bug PostgreSQL would expose (or the
 * reverse). Needs LEDGER_PG_URL (and LEDGER_PG_USER / LEDGER_PG_PASSWORD);
 * CI runs it against a postgres service container.
 */
class PostgresLedgerTest extends LedgerContract {

    static String url;

    @BeforeAll
    static void needPostgres() {
        url = System.getenv("LEDGER_PG_URL");
        ServerProcess.need("postgres", url != null && !url.isBlank(), "LEDGER_PG_URL is not set");
    }

    @Override
    protected String jdbcUrl() {
        return url;
    }

    @Override
    protected Properties jdbcProps() {
        Properties p = new Properties();
        String user = System.getenv("LEDGER_PG_USER");
        String password = System.getenv("LEDGER_PG_PASSWORD");
        if (user != null) {
            p.setProperty("user", user);
        }
        if (password != null) {
            p.setProperty("password", password);
        }
        return p;
    }

    /**
     * PostgreSQL's SSI may or may not abort under this load (it can order the
     * transactions without a conflict); correctness is asserted either way.
     */
    @Override
    protected boolean contentionCausesRetries() {
        return false;
    }
}
