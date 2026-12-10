package dev.stockexchange.gateway.outbound;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.UncheckedIOException;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Random;
import java.util.TreeMap;
import org.junit.jupiter.api.Test;

/**
 * Runs the outbox on {@link SimDisk}, cuts the power after EVERY disk
 * operation, reopens what is left and checks the contract:
 *
 * <ul>
 *   <li>an entry the outbox showed as durable (pending() returned it) is still
 *       there, unchanged, unless the bus acknowledged it;</li>
 *   <li>the cursor never goes back below a completed markPublished, and never
 *       passes an entry the bus did not acknowledge;</li>
 *   <li>pending entries have no gaps.</li>
 * </ul>
 */
class OutboxPowerLossTest {

    private static final Path DIR = Path.of("sim");
    private static final int COMPACT = 4_000;

    /** What the outbox had promised once {@code at} disk operations were done. */
    private record Promise(int at, long durableEnd, long cursor) {
    }

    private record Acked(int at, long end) {
    }

    private static final class World {
        final SimDisk disk = new SimDisk();
        final TreeMap<Long, String> values = new TreeMap<>();
        final List<Promise> promises = new ArrayList<>();
        final List<Acked> acks = new ArrayList<>();
        FileOutbox box;

        void open() {
            box = new FileOutbox(DIR, COMPACT, disk);
            promise();
        }

        /** Everything pending() shows may be relied upon from now on. */
        void promise() {
            List<FileOutbox.Entry> shown = box.pending(Integer.MAX_VALUE);
            long end = shown.isEmpty() ? box.cursor() : shown.get(shown.size() - 1).seq() + 1;
            promises.add(new Promise(disk.operations(), end, box.cursor()));
        }

        void append(String v) {
            values.put(box.append("topic", "key", v), v);
        }

        void publish(int n) {
            List<FileOutbox.Entry> batch = box.pending(n);
            if (!batch.isEmpty()) {
                long end = batch.get(batch.size() - 1).seq() + 1;
                acks.add(new Acked(disk.operations(), end));
                box.markPublished(end);
                promise();
            }
        }
    }

    private static void check(World w, int cut, SimDisk image, String where) {
        long durableEnd = 0;
        long minCursor = 0;
        long maxCursor = 0;
        for (Promise p : w.promises) {
            if (p.at <= cut) {
                durableEnd = Math.max(durableEnd, p.durableEnd);
                minCursor = Math.max(minCursor, p.cursor);
            }
        }
        for (Acked a : w.acks) {
            if (a.at <= cut) {
                maxCursor = Math.max(maxCursor, a.end);
            }
        }
        try (FileOutbox o = new FileOutbox(DIR, COMPACT, image)) {
            assertTrue(o.cursor() >= minCursor, () -> where + ": cursor went back to " + o.cursor());
            assertTrue(o.cursor() <= maxCursor, where + ": cursor passed an entry nobody acknowledged");
            assertTrue(o.nextSeq() >= durableEnd,
                    where + ": lost durable entries, nextSeq " + o.nextSeq() + " < " + durableEnd);
            long expect = o.cursor();
            for (FileOutbox.Entry e : o.pending(Integer.MAX_VALUE)) {
                assertEquals(expect++, e.seq(), where + ": gap");
                assertTrue(e.value().equals(w.values.get(e.seq())), where + ": wrong content at seq " + e.seq());
            }
            assertEquals(o.nextSeq(), expect, where + ": recovered entries must all be durable");
        }
    }

    private static void cutEverywhere(World w, int randomImages, long seed) {
        Random random = new Random(seed);
        for (int cut = 0; cut <= w.disk.operations(); cut++) {
            for (SimDisk.Loss loss : SimDisk.Loss.values()) {
                int images = loss == SimDisk.Loss.RANDOM ? randomImages : 1;
                for (int i = 0; i < images; i++) {
                    String where = "seed " + seed + " cut " + cut + " " + loss + " #" + i;
                    SimDisk image = w.disk.afterPowerCut(cut, loss, random);
                    check(w, cut, image, where);
                    // Power fails again during or right after that recovery.
                    int second = random.nextInt(image.operations() + 1);
                    check(w, cut, image.afterPowerCut(second, loss, random),
                            where + ", again after " + second + " recovery operations");
                }
            }
        }
    }

    @Test
    void random_workloads_survive_a_power_cut_at_every_operation() {
        int kills = 0;
        int failures = 0;
        int compactions = 0;
        for (long seed = 1; seed <= 60; seed++) {
            Random r = new Random(seed);
            World w = new World();
            w.open();
            for (int step = 0; step < 40; step++) {
                if (r.nextInt(8) == 0) {
                    w.disk.killIn = r.nextInt(5);
                }
                if (r.nextInt(10) == 0) {
                    if (r.nextBoolean()) {
                        w.disk.failWriteAfter = r.nextInt(60);
                    } else {
                        w.disk.failSync = true;
                    }
                }
                long sizeBefore = w.box.sizeBytes();
                try {
                    switch (r.nextInt(6)) {
                        case 0, 1, 2 -> w.append("v" + seed + "-" + step + "x".repeat(r.nextInt(4) * 400));
                        case 3, 4 -> {
                            w.box.sync();
                            w.promise();
                        }
                        default -> w.publish(1 + r.nextInt(6));
                    }
                } catch (UncheckedIOException e) {
                    failures++;
                } catch (SimDisk.Killed e) {
                    kills++;
                    w.disk.failWriteAfter = -1;
                    w.disk.failSync = false;
                    w.open();
                    long last = w.values.isEmpty() ? 0 : w.values.lastKey() + 1;
                    assertEquals(last, w.box.nextSeq(), "a process kill alone loses no appended entry");
                }
                if (w.box.sizeBytes() < sizeBefore) {
                    compactions++;
                }
            }
            cutEverywhere(w, 6, seed);
        }
        // Guard against a test that silently stopped exercising anything.
        assertTrue(kills > 50 && failures > 50 && compactions > 20,
                "kills " + kills + ", failures " + failures + ", compactions " + compactions);
    }

    @Test
    void entries_recovered_from_the_page_cache_are_made_durable_before_they_are_shown() {
        World w = new World();
        w.open();
        w.append("only in the page cache");
        w.open();   // kill -9, restart: the bytes are readable but were never fsynced
        assertEquals(1, w.box.pending(10).size());
        cutEverywhere(w, 4, 1);
    }

    @Test
    void a_failed_append_does_not_hide_the_entries_after_it() {
        World w = new World();
        w.open();
        w.append("before");
        w.disk.failWriteAfter = 13;
        assertThrows(UncheckedIOException.class, () -> w.append("disk full"));
        w.append("after");
        w.box.sync();
        w.promise();
        assertEquals(2, w.box.pending(10).size());
        cutEverywhere(w, 4, 2);
    }

    @Test
    void a_sync_after_a_failed_sync_does_not_lie() {
        World w = new World();
        w.open();
        w.append("a");
        w.disk.failSync = true;
        assertThrows(UncheckedIOException.class, w.box::sync);
        assertEquals(List.of(), w.box.pending(10), "not durable: not shown");
        w.box.sync();
        w.promise();
        assertEquals(1, w.box.pending(10).size());
        cutEverywhere(w, 4, 3);
    }

    @Test
    void a_restart_after_a_failed_sync_does_not_lie_either() {
        World w = new World();
        w.open();
        w.append("a");
        w.disk.failSync = true;
        assertThrows(UncheckedIOException.class, w.box::sync);
        w.open();   // the cache still shows the record, marked clean; the platter never got it
        assertEquals(1, w.box.pending(10).size());
        cutEverywhere(w, 4, 4);
    }
}
