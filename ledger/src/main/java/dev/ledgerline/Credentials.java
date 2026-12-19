package dev.ledgerline;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import java.util.Properties;

/**
 * The database account, from the environment as psql reads it: PGUSER, and
 * the password from PGPASSWORD or, better, PGPASSWORD_FILE.
 *
 * <p>A file is what an orchestrator mounts a secret as (loopkube, like
 * Kubernetes, puts secrets in files on a tmpfs). A password in an
 * environment variable sits in /proc/PID/environ for the life of the
 * process; a password read from a file is in memory only.
 */
final class Credentials {
    private Credentials() {}

    /** JDBC properties "user" and "password", as far as the environment gives them. */
    static Properties from(Map<String, String> env) throws IOException {
        Properties p = new Properties();
        String user = env.get("PGUSER");
        if (user != null && !user.isBlank()) {
            p.setProperty("user", user);
        }
        String inline = env.get("PGPASSWORD");
        String file = env.get("PGPASSWORD_FILE");
        if (file != null && !file.isEmpty()) {
            if (inline != null && !inline.isEmpty()) {
                throw new IllegalArgumentException("set PGPASSWORD or PGPASSWORD_FILE, not both");
            }
            p.setProperty("password", firstLine(Path.of(file)));
        } else if (inline != null && !inline.isEmpty()) {
            p.setProperty("password", inline);
        }
        return p;
    }

    /** The first line, without its line ending; never the file's name or content in an error. */
    private static String firstLine(Path path) throws IOException {
        byte[] raw = Files.readAllBytes(path);
        if (raw.length > 4096) {
            throw new IOException("PGPASSWORD_FILE is larger than 4096 bytes: not a password file");
        }
        String s = new String(raw, StandardCharsets.UTF_8);
        int nl = s.indexOf('\n');
        if (nl >= 0) {
            s = s.substring(0, nl);
        }
        if (s.endsWith("\r")) {
            s = s.substring(0, s.length() - 1);
        }
        if (s.isEmpty()) {
            throw new IOException("PGPASSWORD_FILE is empty");
        }
        return s;
    }
}
