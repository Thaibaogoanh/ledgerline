package dev.ledgerline.ledger;

import dev.ledgerline.testsupport.ServerProcess;
import java.security.SecureRandom;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.HexFormat;
import java.util.Properties;
import org.junit.jupiter.api.BeforeAll;

/**
 * The same least-privilege setup on real PostgreSQL. The worker role is
 * created here with a fresh random password, so the test works whether the
 * server trusts local connections (CI) or checks passwords.
 */
class PostgresPrivilegesTest extends PrivilegesContract {

    static String url;
    static String workerPassword;

    @BeforeAll
    static void needPostgres() throws SQLException {
        url = System.getenv("LEDGER_PG_URL");
        ServerProcess.need("postgres", url != null && !url.isBlank(), "LEDGER_PG_URL is not set");
        byte[] secret = new byte[16];
        new SecureRandom().nextBytes(secret);
        workerPassword = HexFormat.of().formatHex(secret);  // hex: safe inside a SQL literal
        try (Connection c = DriverManager.getConnection(url, owner());
             Statement s = c.createStatement()) {
            s.execute("DO $$ BEGIN CREATE ROLE " + WORKER + " LOGIN; "
                    + "EXCEPTION WHEN duplicate_object THEN NULL; END $$");
            s.execute("ALTER ROLE " + WORKER + " PASSWORD '" + workerPassword + "'");
        }
    }

    private static Properties owner() {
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

    @Override
    protected String jdbcUrl() {
        return url;
    }

    @Override
    protected Properties ownerProps() {
        return owner();
    }

    @Override
    protected Properties workerProps() {
        Properties p = new Properties();
        p.setProperty("user", WORKER);
        p.setProperty("password", workerPassword);
        return p;
    }
}
