package dev.ledgerline.testsupport;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.function.Function;
import org.junit.jupiter.api.Assumptions;

/**
 * Runs one of our servers (loopdb-server, loopmq-broker) as a real child
 * process, so tests exercise the real binary, the real socket and the real
 * files, and can kill it hard (TerminateProcess on Windows, SIGKILL on Linux:
 * no destructor, no flush, the same as a power cut from the process's view).
 *
 * <p>Binary lookup: env var (LOOPDB_SERVER / LOOPMQ_BROKER), else the default
 * build output next to this module. Missing binary = test skipped, unless the
 * component is listed in LEDGERLINE_REQUIRE (CI sets it so nothing is skipped
 * silently).
 */
public final class ServerProcess implements AutoCloseable {

    private final String name;
    private final Function<Integer, List<String>> command;
    private final String readyMarker;
    private final int port;
    private Path dataDir;   // a directory only this process writes to, or null
    private Process process;
    private final List<String> output = new ArrayList<>();

    private ServerProcess(String name, Function<Integer, List<String>> command, String readyMarker, int port) {
        this.name = name;
        this.command = command;
        this.readyMarker = readyMarker;
        this.port = port;
    }

    /** loopdb-server on a fresh data file in {@code dir}. */
    public static ServerProcess loopdb(Path dir) {
        Path bin = locate("loopdb", "LOOPDB_SERVER", "../loopdb/target/release/loopdb-server");
        Path data = dir.resolve("ledger.db");
        int port = freePort();
        return new ServerProcess("loopdb", p -> List.of(bin.toString(), "--data", data.toString(),
                "--listen", "127.0.0.1:" + p, "--idle-in-transaction-timeout-secs", "30"),
                "loopdb listening on", port).start();
    }

    /** loopmq-broker on a fresh data directory in {@code dir}. */
    public static ServerProcess loopmq(Path dir) {
        Path bin = locate("loopmq", "LOOPMQ_BROKER", "../loopmq/build/loopmq-broker");
        Path data = dir.resolve("mq-data");
        int port = freePort();
        ServerProcess broker = new ServerProcess("loopmq", p -> List.of(bin.toString(), "--data", data.toString(),
                "--port", Integer.toString(p), "--fsync", "every"),
                "loopmq-broker listening on", port);
        broker.dataDir = data;
        return broker.start();
    }

    /**
     * A JVM running {@code mainClass} with this test's classpath (e.g. the
     * settlement worker as its own process, so chaos tests can kill -9 it).
     */
    public static ServerProcess java(String name, String readyMarker, String mainClass, String... args) {
        String javaBin = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        String cp = System.getProperty("java.class.path");
        return new ServerProcess(name, p -> {
            List<String> cmd = new ArrayList<>(List.of(javaBin, "-cp", cp, mainClass));
            cmd.addAll(List.of(args));
            return cmd;
        }, readyMarker, freePort()).start();
    }

    /** Every output line so far that contains {@code needle}. */
    public List<String> outputLines(String needle) {
        synchronized (output) {
            return output.stream().filter(l -> l.contains(needle)).toList();
        }
    }

    public int port() {
        return port;
    }

    public String jdbcUrl() {
        return "jdbc:postgresql://127.0.0.1:" + port + "/ledger";
    }

    /** Hard kill (no graceful shutdown), then wait for the OS to reap it. */
    public void kill() {
        process.destroyForcibly();
        try {
            process.waitFor(10, TimeUnit.SECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    /** Kill, then start again on the same data and port (crash recovery). */
    public ServerProcess restart() {
        kill();
        return start();
    }

    /** Kill, stay down for {@code downtime}, start again (chaos testing). */
    public ServerProcess restart(java.time.Duration downtime) {
        kill();
        try {
            Thread.sleep(downtime.toMillis());
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        return start();
    }

    private ServerProcess start() {
        BlockingQueue<String> ready = new ArrayBlockingQueue<>(1);
        // After a kill, Windows can keep the port or the data file busy for a
        // while (handle teardown, antivirus scanning the file). Retry for up
        // to ~30 s and keep every attempt's output for the failure message.
        for (int attempt = 0; attempt < 150; attempt++) {
            try {
                ProcessBuilder pb = new ProcessBuilder(command.apply(port)).redirectErrorStream(true);
                process = pb.start();
            } catch (IOException e) {
                throw new IllegalStateException("cannot start " + name, e);
            }
            Process p = process;
            Thread reader = new Thread(() -> {
                try (BufferedReader r = new BufferedReader(
                        new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = r.readLine()) != null) {
                        synchronized (output) {
                            output.add(line);
                        }
                        if (line.contains(readyMarker)) {
                            ready.offer(line);
                        }
                    }
                } catch (IOException ignored) {
                    // process died; handled by the caller
                }
            }, name + "-stdout");
            reader.setDaemon(true);
            reader.start();
            try {
                long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(15);
                while (System.nanoTime() < deadline) {
                    if (ready.poll(50, TimeUnit.MILLISECONDS) != null) {
                        return this;
                    }
                    if (!p.isAlive()) {
                        break;
                    }
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException(e);
            }
            p.destroyForcibly();
            try {
                Thread.sleep(200);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        throw new IllegalStateException(name + " did not start; output: " + output());
    }

    public String output() {
        synchronized (output) {
            return String.join("\n", output);
        }
    }

    @Override
    public void close() {
        if (process != null) {
            kill();
            awaitRelease();
        }
    }

    /**
     * Windows can report a killed process as gone while its file handles are
     * still being torn down; JUnit then fails to delete the @TempDir. A
     * directory with open files in it cannot be renamed there, so renaming
     * tells when they are closed. Elsewhere the first rename succeeds. If it
     * never does, JUnit's own cleanup reports the file that is still in use.
     */
    private void awaitRelease() {
        if (dataDir == null || !Files.isDirectory(dataDir)) {
            return;
        }
        Path released = dataDir.resolveSibling(dataDir.getFileName() + "-closed");
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (System.nanoTime() < deadline) {
            try {
                Files.move(dataDir, released);
                return;
            } catch (IOException stillOpen) {
                try {
                    Thread.sleep(10);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return;
                }
            }
        }
    }

    // ----------------------------------------------------------------- util

    public static boolean required(String component) {
        String req = System.getenv().getOrDefault("LEDGERLINE_REQUIRE", "");
        for (String r : req.split(",")) {
            if (r.trim().equalsIgnoreCase(component)) {
                return true;
            }
        }
        return false;
    }

    /** Skips the test (or fails it, when required) if {@code ok} is false. */
    public static void need(String component, boolean ok, String why) {
        if (!ok && required(component)) {
            throw new AssertionError(component + " is required (LEDGERLINE_REQUIRE) but " + why);
        }
        Assumptions.assumeTrue(ok, component + " not available: " + why);
    }

    private static Path locate(String component, String env, String relative) {
        String fromEnv = System.getenv(env);
        boolean windows = System.getProperty("os.name").toLowerCase(Locale.ROOT).contains("win");
        Path p = fromEnv != null ? Path.of(fromEnv) : Path.of(relative + (windows ? ".exe" : ""));
        need(component, Files.isExecutable(p), "no binary at " + p.toAbsolutePath() + " (set " + env + ")");
        return p.toAbsolutePath();
    }

    private static int freePort() {
        try (ServerSocket s = new ServerSocket(0)) {
            return s.getLocalPort();
        } catch (IOException e) {
            throw new IllegalStateException(e);
        }
    }
}
