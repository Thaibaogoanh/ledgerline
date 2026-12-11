package dev.ledgerline.ledger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import dev.ledgerline.testsupport.ServerProcess;
import java.nio.file.Path;
import java.sql.DriverManager;
import java.sql.SQLException;
import java.util.Map;
import java.util.Properties;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Least privilege on loopdb, logging in with SCRAM-SHA-256 through pgjdbc. */
class LoopDbPrivilegesTest extends PrivilegesContract {

    @TempDir
    static Path dir;

    static ServerProcess db;

    @BeforeAll
    static void start() {
        db = ServerProcess.loopdb(dir, Map.of("ledger_owner", true, WORKER, false));
    }

    @AfterAll
    static void stop() {
        if (db != null) {
            db.close();
        }
    }

    @Override
    protected String jdbcUrl() {
        return db.jdbcUrl();
    }

    @Override
    protected Properties ownerProps() {
        return db.login("ledger_owner");
    }

    @Override
    protected Properties workerProps() {
        return db.login(WORKER);
    }

    @Test
    void a_wrong_password_or_no_password_is_refused() {
        Properties wrong = db.login(WORKER);
        wrong.setProperty("password", "not-" + wrong.getProperty("password"));
        Properties none = new Properties();
        none.setProperty("user", WORKER);
        for (Properties p : new Properties[] {wrong, none}) {
            SQLException e = assertThrows(SQLException.class,
                    () -> DriverManager.getConnection(jdbcUrl(), p).close());
            // 28P01 invalid_password; pgjdbc reports a missing password itself (08004).
            String state = e.getSQLState();
            assertEquals(true, "28P01".equals(state) || "08004".equals(state), state + ": " + e.getMessage());
        }
    }
}
