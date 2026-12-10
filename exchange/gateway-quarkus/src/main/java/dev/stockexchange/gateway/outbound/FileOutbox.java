package dev.stockexchange.gateway.outbound;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.zip.CRC32;

/**
 * Durable outbox: every message the gateway owes the event bus is first
 * appended here, and only removed (by moving the cursor) after the bus
 * acknowledged it. A crash, a full in-memory queue or a bus outage therefore
 * delays messages instead of losing them.
 *
 * <pre>
 *   outbox.log   records: [len u32][crc32 u32][seq u64][topic][key][value]
 *                (len and crc cover seq..end; strings are [u16 length][UTF-8])
 *   cursor       one line: the first seq NOT yet acknowledged by the bus,
 *                replaced atomically (write tmp, fsync, rename)
 * </pre>
 *
 * Opening scans the log, stops at the first truncated or corrupt record (a
 * torn write from a crash) and reloads every record at or after the cursor as
 * pending.
 *
 * <p>One operation, {@link #rebuild()}, writes the pending entries to a NEW
 * file, fsyncs it and renames it over the log. It runs:
 * <ul>
 *   <li>at open: bytes read back may exist only in the page cache (the previous
 *       process was killed before its fsync), or be pages whose fsync FAILED,
 *       which Linux marks clean, so that fsyncing the old file again would
 *       succeed without writing them;</li>
 *   <li>after a failed fsync: the old file can no longer be trusted, the
 *       entries in memory can;</li>
 *   <li>when everything is published and the log is bigger than
 *       {@code compactBytes}. Sequence numbers continue from the cursor, they
 *       are never reused.</li>
 * </ul>
 *
 * <p>Delivery is at-least-once: a crash after the bus acknowledged a batch but
 * before the cursor moved re-sends that batch. Consumers must be idempotent;
 * the ledger is (execution id).
 *
 * <p>Thread safety: every public method is synchronized. Appends come from
 * request threads, sync/pending/markPublished from the single relay thread.
 */
public final class FileOutbox implements AutoCloseable {

    /** One message for the bus. */
    public record Entry(long seq, String topic, String key, String value) {
    }

    private static final int HEADER = 8;          // len + crc
    private static final int MAX_RECORD = 16 << 20;

    private final OutboxDisk disk;
    private final Path dir;
    private final Path log;
    private final Path cursorFile;
    private final long compactBytes;
    private final ArrayDeque<Entry> pending = new ArrayDeque<>();
    private OutboxDisk.File file;   // null: the log on disk is not trusted, rebuild before use
    private boolean closed;
    private long nextSeq;
    private long durableSeq;     // records below this are fsynced
    private long cursor;         // records below this are acknowledged by the bus
    private long size;

    public FileOutbox(Path dir, long compactBytes) {
        this(dir, compactBytes, OutboxDisk.NIO);
    }

    FileOutbox(Path dir, long compactBytes, OutboxDisk disk) {
        this.disk = disk;
        this.dir = dir;
        this.log = dir.resolve("outbox.log");
        this.cursorFile = dir.resolve("cursor");
        this.compactBytes = compactBytes;
        try {
            disk.createDirectories(dir);
            byte[] c = disk.read(cursorFile);
            cursor = c == null ? 0 : Long.parseLong(new String(c, StandardCharsets.US_ASCII).trim());
            nextSeq = cursor;
            byte[] content = disk.read(log);
            if (content != null) {
                recover(content);
            }
            // The cursor just read may be a rename that is not durable yet, and
            // rebuild() drops the entries below it: the cursor goes first.
            disk.syncDirectory(dir);
            rebuild();
        } catch (IOException e) {
            throw new UncheckedIOException("cannot open outbox in " + dir, e);
        }
    }

    /** Loads the pending entries, up to the first torn record. */
    private void recover(byte[] content) {
        ByteBuffer in = ByteBuffer.wrap(content).order(ByteOrder.LITTLE_ENDIAN);
        while (in.remaining() >= HEADER) {
            int len = in.getInt();
            int crc = in.getInt();
            if (len < 8 || len > MAX_RECORD || len > in.remaining()) {
                break;  // truncated: the write never finished
            }
            if (crc(content, in.position(), len) != crc) {
                break;  // torn or corrupt: nothing after it can be trusted
            }
            ByteBuffer body = in.slice(in.position(), len).order(ByteOrder.LITTLE_ENDIAN);
            in.position(in.position() + len);
            Entry e = decode(body);
            if (e.seq() >= cursor) {
                pending.addLast(e);
                nextSeq = e.seq() + 1;
            }
        }
    }

    /**
     * Replaces the log by a new file holding exactly the pending entries. When
     * it returns, all of them are durable. If it throws, the previous log is
     * still in place (or already replaced by a complete one), the entries are
     * still in memory, and the next append or sync tries again.
     */
    private void rebuild() throws IOException {
        if (closed) {
            throw new IOException("outbox is closed");
        }
        abandonFile();
        Path tmp = dir.resolve("outbox.log.tmp");
        OutboxDisk.File fresh = disk.create(tmp);
        long written = 0;
        try {
            for (Entry e : pending) {
                ByteBuffer b = encode(e);
                int n = b.remaining();
                fresh.write(b, written);
                written += n;
            }
            fresh.sync();
            disk.rename(tmp, log);
            disk.syncDirectory(dir);
        } catch (IOException e) {
            try {
                fresh.close();
            } catch (IOException suppressed) {
                e.addSuppressed(suppressed);
            }
            throw e;
        }
        file = fresh;
        size = written;
        durableSeq = nextSeq;
    }

    /** From here on the log on disk is not trusted; {@link #rebuild()} replaces it. */
    private void abandonFile() {
        OutboxDisk.File old = file;
        file = null;
        if (old != null) {
            try {
                old.close();
            } catch (IOException ignored) {
                // nothing in it is needed any more: the pending entries are in memory
            }
        }
    }

    /**
     * Appends one message (written to the OS, NOT fsynced: cheap enough for a
     * request thread). It becomes durable at the relay's next {@link #sync()}.
     */
    public synchronized long append(String topic, String key, String value) {
        Entry entry = new Entry(nextSeq, topic, key, value);
        ByteBuffer b = encode(entry);
        int n = b.remaining();
        try {
            if (file == null) {
                rebuild();
            }
            // At an explicit position: half a record left by a failed write (disk
            // full) is overwritten by the next append instead of hiding it.
            file.write(b, size);
        } catch (IOException e) {
            throw new UncheckedIOException("outbox append failed", e);
        }
        // Only now: a failed append uses no sequence number.
        nextSeq++;
        size += n;
        pending.addLast(entry);
        return entry.seq();
    }

    /**
     * fsync: everything appended so far survives a power loss. One call covers
     * many appends. A failed fsync is never retried on the same file: the
     * kernel may have dropped the pages, and the retry would report success.
     */
    public synchronized void sync() {
        if (durableSeq == nextSeq) {
            return;
        }
        try {
            if (file == null) {
                rebuild();
                return;
            }
            try {
                file.sync();
            } catch (IOException e) {
                abandonFile();
                throw e;
            }
        } catch (IOException e) {
            throw new UncheckedIOException("outbox fsync failed", e);
        }
        durableSeq = nextSeq;
    }

    /** Up to {@code max} durable, not yet acknowledged entries, oldest first. */
    public synchronized List<Entry> pending(int max) {
        List<Entry> out = new ArrayList<>(Math.min(max, pending.size()));
        for (Entry e : pending) {
            if (out.size() >= max || e.seq() >= durableSeq) {
                break;
            }
            out.add(e);
        }
        return out;
    }

    /** The bus acknowledged every entry below {@code nextUnacked}: move the cursor durably. */
    public synchronized void markPublished(long nextUnacked) {
        if (nextUnacked <= cursor) {
            return;
        }
        try {
            Path tmp = dir.resolve("cursor.tmp");
            try (OutboxDisk.File f = disk.create(tmp)) {
                f.write(ByteBuffer.wrap((nextUnacked + "\n").getBytes(StandardCharsets.US_ASCII)), 0);
                f.sync();
            }
            disk.rename(tmp, cursorFile);
            disk.syncDirectory(dir);
            cursor = nextUnacked;
            while (!pending.isEmpty() && pending.peekFirst().seq() < cursor) {
                pending.removeFirst();
            }
            if (pending.isEmpty() && size > compactBytes) {
                // Everything is on the bus: the log content is no longer needed.
                // The cursor file (already durable) keeps the numbering.
                rebuild();
            }
        } catch (IOException e) {
            throw new UncheckedIOException("cannot move outbox cursor", e);
        }
    }

    public synchronized long cursor() {
        return cursor;
    }

    public synchronized long nextSeq() {
        return nextSeq;
    }

    public synchronized int pendingCount() {
        return pending.size();
    }

    public synchronized long sizeBytes() {
        return size;
    }

    @Override
    public synchronized void close() {
        closed = true;
        abandonFile();
    }

    private static ByteBuffer encode(Entry e) {
        byte[] t = e.topic().getBytes(StandardCharsets.UTF_8);
        byte[] k = e.key() == null ? new byte[0] : e.key().getBytes(StandardCharsets.UTF_8);
        byte[] v = e.value().getBytes(StandardCharsets.UTF_8);
        int len = 8 + 2 + t.length + 2 + k.length + v.length;
        if (len > MAX_RECORD || t.length > 0xFFFF || k.length > 0xFFFF) {
            throw new IllegalArgumentException("outbox record too large: " + len + " bytes");
        }
        ByteBuffer b = ByteBuffer.allocate(HEADER + len).order(ByteOrder.LITTLE_ENDIAN);
        b.putInt(len).putInt(0);
        b.putLong(e.seq()).putShort((short) t.length).put(t).putShort((short) k.length).put(k).put(v);
        b.putInt(4, crc(b.array(), HEADER, len));
        return b.flip();
    }

    private static int crc(byte[] bytes, int offset, int length) {
        CRC32 c = new CRC32();
        c.update(bytes, offset, length);
        return (int) c.getValue();
    }

    private static Entry decode(ByteBuffer b) {
        long seq = b.getLong();
        String topic = str(b, Short.toUnsignedInt(b.getShort()));
        String key = str(b, Short.toUnsignedInt(b.getShort()));
        String value = str(b, b.remaining());
        return new Entry(seq, topic, key, value);
    }

    private static String str(ByteBuffer b, int n) {
        byte[] a = new byte[n];
        b.get(a);
        return new String(a, StandardCharsets.UTF_8);
    }
}
