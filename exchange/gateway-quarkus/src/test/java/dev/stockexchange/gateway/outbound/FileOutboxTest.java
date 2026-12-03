package dev.stockexchange.gateway.outbound;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.RandomAccessFile;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Plain JUnit (no Quarkus): the outbox and the relay are framework-free. */
class FileOutboxTest {

    @TempDir
    Path dir;

    private static List<String> values(List<FileOutbox.Entry> entries) {
        return entries.stream().map(FileOutbox.Entry::value).toList();
    }

    @Test
    void entries_become_visible_only_after_sync() {
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            o.append("t", "k", "a");
            assertEquals(List.of(), o.pending(10), "not fsynced yet: the relay must not send it");
            o.sync();
            assertEquals(List.of("a"), values(o.pending(10)));
        }
    }

    @Test
    void unpublished_entries_survive_a_restart_and_published_ones_do_not_come_back() {
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            for (int i = 0; i < 5; i++) {
                o.append("trading-executions", "ACME", "v" + i);
            }
            o.sync();
            o.markPublished(2);   // v0, v1 acknowledged
        }
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            assertEquals(2, o.cursor());
            assertEquals(List.of("v2", "v3", "v4"), values(o.pending(10)));
            FileOutbox.Entry first = o.pending(1).get(0);
            assertEquals("trading-executions", first.topic());
            assertEquals("ACME", first.key());
            assertEquals(2, first.seq());
            assertEquals(5, o.append("t", null, "v5"), "numbering continues, never reused");
        }
    }

    @Test
    void torn_tail_is_cut_and_everything_before_it_is_kept() throws Exception {
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            o.append("t", "k", "complete-1");
            o.append("t", "k", "complete-2");
            o.append("t", "k", "torn-by-power-loss");
            o.sync();
        }
        Path log = dir.resolve("outbox.log");
        long full = Files.size(log);
        try (RandomAccessFile f = new RandomAccessFile(log.toFile(), "rw")) {
            f.setLength(full - 5);   // the last record only half reached the disk
        }
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            assertEquals(List.of("complete-1", "complete-2"), values(o.pending(10)));
            assertTrue(Files.size(log) < full - 5, "the torn bytes were truncated away");
            o.append("t", "k", "after-recovery");
            o.sync();
        }
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            assertEquals(List.of("complete-1", "complete-2", "after-recovery"), values(o.pending(10)));
        }
    }

    @Test
    void a_corrupt_record_stops_recovery_there() throws Exception {
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            o.append("t", "k", "rec-1");
            o.append("t", "k", "rec-2");
            o.append("t", "k", "rec-3");
            o.sync();
        }
        Path log = dir.resolve("outbox.log");
        byte[] bytes = Files.readAllBytes(log);
        int recordSize = bytes.length / 3;   // identical sizes
        bytes[recordSize + recordSize - 1] ^= 0x01;   // flip a bit inside the 2nd record's value
        Files.write(log, bytes);
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            assertEquals(List.of("rec-1"), values(o.pending(10)),
                    "nothing after a CRC mismatch can be trusted");
        }
    }

    @Test
    void log_is_compacted_once_everything_is_published() throws Exception {
        try (FileOutbox o = new FileOutbox(dir, 100)) {
            for (int i = 0; i < 10; i++) {
                o.append("t", "k", "value-" + i);
            }
            o.sync();
            assertTrue(o.sizeBytes() > 100);
            o.markPublished(5);
            assertTrue(o.sizeBytes() > 100, "entries 5..9 still pending: no compaction");
            o.markPublished(10);
            assertEquals(0, o.sizeBytes());
            assertEquals(0, Files.size(dir.resolve("outbox.log")));
            assertEquals(10, o.append("t", "k", "next"));
            o.sync();
        }
        try (FileOutbox o = new FileOutbox(dir, 100)) {
            assertEquals(10, o.cursor());
            assertEquals(List.of("next"), values(o.pending(10)));
            assertEquals(10, o.pending(1).get(0).seq());
        }
    }

    @Test
    void relay_moves_the_cursor_only_after_the_bus_acknowledged() {
        List<String> bus = new ArrayList<>();
        AtomicInteger failNext = new AtomicInteger();
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            OutboxRelay relay = new OutboxRelay(o, batch -> {
                for (FileOutbox.Entry e : batch) {
                    if (failNext.get() > 0 && e.value().equals("c")) {
                        failNext.decrementAndGet();
                        throw new IllegalStateException("broker down after receiving a, b");
                    }
                    bus.add(e.value());
                }
            }, 10);

            for (String v : List.of("a", "b", "c", "d")) {
                o.append("t", "k", v);
            }
            failNext.set(1);
            assertEquals(-1, relay.runOnce());
            assertEquals(0, o.cursor(), "nothing acknowledged as a whole: cursor stays");
            assertEquals(4, o.pendingCount());

            assertEquals(4, relay.runOnce());
            assertEquals(4, o.cursor());
            // at-least-once: a and b were sent twice, nothing was lost, order kept
            assertEquals(List.of("a", "b", "a", "b", "c", "d"), bus);
            assertEquals(0, relay.runOnce());
            assertEquals(1, relay.failures());
            assertEquals(4, relay.published());
        }
    }

    @Test
    void relay_sends_in_batches_in_order() {
        List<Integer> batchSizes = new ArrayList<>();
        List<String> bus = new ArrayList<>();
        try (FileOutbox o = new FileOutbox(dir, 1 << 20)) {
            OutboxRelay relay = new OutboxRelay(o, batch -> {
                batchSizes.add(batch.size());
                batch.forEach(e -> bus.add(e.value()));
            }, 3);
            for (int i = 0; i < 7; i++) {
                o.append("t", "k", Integer.toString(i));
            }
            while (relay.runOnce() > 0) {
                // drain
            }
            assertEquals(List.of(3, 3, 1), batchSizes);
            assertEquals(List.of("0", "1", "2", "3", "4", "5", "6"), bus);
        }
    }
}
