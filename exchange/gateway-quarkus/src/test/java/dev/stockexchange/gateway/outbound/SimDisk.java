package dev.stockexchange.gateway.outbound;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;

/**
 * An in-memory disk with a page cache. Reads see the cache (what a process
 * restarted after kill -9 sees). {@link #afterPowerCut} builds a new disk with
 * only what could be on the platter: synced operations are there; every other
 * one is, independently, lost, kept, torn at 512-byte sectors, or zero-filled.
 * A failed sync behaves like Linux: the dirty pages are dropped from the
 * to-write list, so a LATER successful sync does not save them.
 */
final class SimDisk implements OutboxDisk {

    /** Thrown instead of performing an operation: kill -9 at that instant. */
    static final class Killed extends Error {
        Killed() {
            super("killed", null, false, false);
        }
    }

    enum Loss { NOTHING_UNSYNCED_SURVIVES, EVERYTHING_SURVIVES, SIZES_WITHOUT_DATA, RANDOM }

    private enum Kind { WRITE, TRUNCATE, SYNC, FAILED_SYNC, LINK, RENAME, SYNC_DIR }

    private record Op(Kind kind, int inode, long pos, byte[] data, Path from, Path to) {
    }

    private static final int SECTOR = 512;

    private final List<Op> ops = new ArrayList<>();
    private final Map<Path, Integer> names = new HashMap<>();
    private final Map<Integer, byte[]> cache = new HashMap<>();
    private final Map<Path, Integer> initialNames = new HashMap<>();
    private final Map<Integer, byte[]> initialData = new HashMap<>();
    private int nextInode;

    int killIn = -1;            // kill at the n-th operation from now (0 = the next one)
    int failWriteAfter = -1;    // the next write stores this many bytes (never all), then ENOSPC
    boolean failSync;

    int operations() {
        return ops.size();
    }

    private void add(Kind kind, int inode, long pos, byte[] data, Path from, Path to) {
        ops.add(new Op(kind, inode, pos, data, from, to));
    }

    private void maybeKill() {
        if (killIn >= 0 && killIn-- == 0) {
            throw new Killed();
        }
    }

    @Override
    public void createDirectories(Path dir) {
        // the directory is taken as existing and durable; not part of the model
    }

    @Override
    public byte[] read(Path file) {
        Integer inode = names.get(file);
        return inode == null ? null : cache.get(inode).clone();
    }

    @Override
    public File create(Path path) {
        maybeKill();
        Integer existing = names.get(path);
        int inode;
        if (existing == null) {
            inode = nextInode++;
            names.put(path, inode);
            cache.put(inode, new byte[0]);
            add(Kind.LINK, inode, 0, null, null, path);
        } else {
            inode = existing;
            cache.put(inode, new byte[0]);
            add(Kind.TRUNCATE, inode, 0, null, null, null);
        }
        return new File() {
            @Override
            public void write(ByteBuffer src, long position) throws IOException {
                maybeKill();
                boolean fail = failWriteAfter >= 0;
                byte[] d = new byte[fail ? Math.min(failWriteAfter, src.remaining() - 1) : src.remaining()];
                failWriteAfter = -1;
                src.get(d);
                cache.put(inode, applyWrite(cache.get(inode), position, d));
                add(Kind.WRITE, inode, position, d, null, null);
                if (fail) {
                    throw new IOException("No space left on device (simulated)");
                }
            }

            @Override
            public void sync() throws IOException {
                maybeKill();
                if (failSync) {
                    failSync = false;
                    add(Kind.FAILED_SYNC, inode, 0, null, null, null);
                    throw new IOException("Input/output error (simulated)");
                }
                add(Kind.SYNC, inode, 0, null, null, null);
            }

            @Override
            public void close() {
            }
        };
    }

    @Override
    public void rename(Path from, Path to) throws IOException {
        maybeKill();
        Integer inode = names.remove(from);
        if (inode == null) {
            throw new IOException("no such file: " + from);
        }
        names.put(to, inode);
        add(Kind.RENAME, inode, 0, null, from, to);
    }

    @Override
    public void syncDirectory(Path dir) {
        maybeKill();
        add(Kind.SYNC_DIR, -1, 0, null, null, null);
    }

    /** The disk found at the next boot if the power failed after the first {@code cut} operations. */
    SimDisk afterPowerCut(int cut, Loss loss, Random random) {
        boolean[] durable = new boolean[cut];
        boolean[] dropped = new boolean[cut];
        for (int i = 0; i < cut; i++) {
            Op s = ops.get(i);
            for (int j = 0; j < i; j++) {
                Op o = ops.get(j);
                boolean data = o.kind == Kind.WRITE || o.kind == Kind.TRUNCATE;
                boolean link = o.kind == Kind.LINK || o.kind == Kind.RENAME;
                if (s.kind == Kind.SYNC && data && o.inode == s.inode && !dropped[j]
                        || s.kind == Kind.SYNC_DIR && link) {
                    durable[j] = true;
                } else if (s.kind == Kind.FAILED_SYNC && data && o.inode == s.inode && !durable[j]) {
                    dropped[j] = true;
                }
            }
        }
        Map<Path, Integer> outNames = new HashMap<>(initialNames);
        Map<Integer, byte[]> outData = new HashMap<>(initialData);
        for (int i = 0; i < cut; i++) {
            Op o = ops.get(i);
            // 0 lost, 1 kept, 2 torn, 3 zero-filled (the size reached the disk, the data did not)
            int fate = durable[i] ? 1 : switch (loss) {
                case NOTHING_UNSYNCED_SURVIVES -> 0;
                case EVERYTHING_SURVIVES -> dropped[i] ? 0 : 1;
                case SIZES_WITHOUT_DATA -> 3;
                case RANDOM -> random.nextInt(4);
            };
            if (fate == 0) {
                continue;
            }
            switch (o.kind) {
                case WRITE -> {
                    byte[] before = outData.getOrDefault(o.inode, new byte[0]);
                    byte[] d = o.data.clone();
                    for (int k = 0; fate >= 2 && k < d.length; ) {
                        int end = (int) Math.min(d.length, k + SECTOR - (o.pos + k) % SECTOR);
                        if (fate == 3 || random.nextBoolean()) {
                            for (int b = k; b < end; b++) {
                                long at = o.pos + b;
                                d[b] = at < before.length ? before[(int) at] : 0;
                            }
                        }
                        k = end;
                    }
                    outData.put(o.inode, applyWrite(before, o.pos, d));
                }
                case TRUNCATE -> outData.put(o.inode,
                        Arrays.copyOf(outData.getOrDefault(o.inode, new byte[0]), (int) o.pos));
                case LINK -> outNames.put(o.to, o.inode);
                case RENAME -> {
                    outNames.remove(o.from);
                    outNames.put(o.to, o.inode);
                }
                default -> {
                }
            }
        }
        SimDisk d = new SimDisk();
        d.nextInode = nextInode;
        for (Map.Entry<Path, Integer> e : outNames.entrySet()) {
            byte[] content = outData.getOrDefault(e.getValue(), new byte[0]);
            d.initialNames.put(e.getKey(), e.getValue());
            d.initialData.put(e.getValue(), content);
            d.names.put(e.getKey(), e.getValue());
            d.cache.put(e.getValue(), content);
        }
        return d;
    }

    private static byte[] applyWrite(byte[] old, long pos, byte[] d) {
        byte[] out = Arrays.copyOf(old, (int) Math.max(old.length, pos + d.length));
        System.arraycopy(d, 0, out, (int) pos, d.length);
        return out;
    }
}
