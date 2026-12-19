package dev.ledgerline;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.ledger.Execution;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class CredentialsTest {
    @TempDir
    Path dir;

    private Path file(String content) throws IOException {
        Path f = dir.resolve("pw-" + content.length() + "-" + content.hashCode());
        Files.writeString(f, content);
        return f;
    }

    @Test
    void passwordFromAFileAsAnOrchestratorMountsIt() throws IOException {
        Properties p = Credentials.from(Map.of("PGUSER", "worker", "PGPASSWORD_FILE", file("s3cret\n").toString()));
        assertEquals("worker", p.getProperty("user"));
        assertEquals("s3cret", p.getProperty("password"));
        // First line only; a Windows line ending too.
        assertEquals("a b", Credentials.from(Map.of("PGPASSWORD_FILE", file("a b\r\nsecond").toString())).getProperty("password"));
        assertEquals("nonl", Credentials.from(Map.of("PGPASSWORD_FILE", file("nonl").toString())).getProperty("password"));
    }

    @Test
    void inlinePasswordStillWorksButNotBoth() throws IOException {
        assertEquals("x", Credentials.from(Map.of("PGPASSWORD", "x")).getProperty("password"));
        Path f = file("y\n");
        IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> Credentials.from(Map.of("PGPASSWORD", "x", "PGPASSWORD_FILE", f.toString())));
        assertTrue(e.getMessage().contains("not both"));
        Properties none = Credentials.from(Map.of());
        assertFalse(none.containsKey("user") || none.containsKey("password"));
    }

    @Test
    void badFilesAreRefusedWithoutShowingThem() throws IOException {
        for (String bad : new String[] {"", "\n", "x".repeat(5000)}) {
            Path f = file(bad);
            IOException e = assertThrows(IOException.class, () -> Credentials.from(Map.of("PGPASSWORD_FILE", f.toString())));
            assertFalse(e.getMessage().contains("xxxx"), e.getMessage());
        }
        assertThrows(IOException.class, () -> Credentials.from(Map.of("PGPASSWORD_FILE", dir.resolve("missing").toString())));
    }

    @Test
    void aSeedAlwaysGivesTheSameExecutions() {
        Execution[] a = Executions.fromSeed(7, 500, 20);
        Execution[] b = Executions.fromSeed(7, 500, 20);
        assertEquals(500, a.length);
        Set<Long> ids = new HashSet<>();
        for (int i = 0; i < a.length; i++) {
            assertEquals(a[i], b[i]);
            assertTrue(ids.add(a[i].executionId()), "repeated id");
            assertTrue(a[i].buyAccountId() >= 1 && a[i].buyAccountId() <= 20);
        }
        assertEquals(7_000_000_000L, a[0].executionId());
        // Another seed: other ids, so two runs never collide.
        for (Execution e : Executions.fromSeed(8, 500, 20)) {
            assertFalse(ids.contains(e.executionId()));
        }
        assertThrows(IllegalArgumentException.class, () -> Executions.fromSeed(0, 1, 1));
        assertThrows(IllegalArgumentException.class, () -> Executions.fromSeed(1, -1, 1));
        assertThrows(IllegalArgumentException.class, () -> Executions.fromSeed(1, 1, 0));
    }
}
