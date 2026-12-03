package dev.stockexchange.gateway.outbound;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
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
 * torn write from a crash), truncates it away, and reloads every record at or
 * after the cursor as pending. When everything is published and the log is
 * bigger than {@code compactBytes}, the log is truncated to zero: sequence
 * numbers continue from the cursor, they are never reused.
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

    private final Path log;
    private final Path cursorFile;
    private final long compactBytes;
    private final FileChannel channel;
    private final ArrayDeque<Entry> pending = new ArrayDeque<>();
    private long nextSeq;
    private long durableSeq;     // records below this are fsynced
    private long cursor;         // records below this are acknowledged by the bus
    private long size;

    public FileOutbox(Path dir, long compactBytes) {
        this.log = dir.resolve("outbox.log");
        this.cursorFile = dir.resolve("cursor");
        this.compactBytes = compactBytes;
        try {
            Files.createDirectories(dir);
            cursor = Files.exists(cursorFile)
                    ? Long.parseLong(Files.readString(cursorFile, StandardCharsets.US_ASCII).trim())
                    : 0;
            channel = FileChannel.open(log, StandardOpenOption.CREATE, StandardOpenOption.READ,
                    StandardOpenOption.WRITE);
            nextSeq = cursor;
            size = recover();
            durableSeq = nextSeq;
        } catch (IOException e) {
            throw new UncheckedIOException("cannot open outbox in " + dir, e);
        }
    }

    /** Scans the log, keeps pending entries, cuts a torn tail. Returns the valid size. */
    private long recover() throws IOException {
        long fileSize = channel.size();
        long pos = 0;
        ByteBuffer head = ByteBuffer.allocate(HEADER).order(ByteOrder.LITTLE_ENDIAN);
        while (pos + HEADER <= fileSize) {
            head.clear();
            channel.read(head, pos);
            head.flip();
            int len = head.getInt();
            long crc = Integer.toUnsignedLong(head.getInt());
            if (len < 8 || len > MAX_RECORD || pos + HEADER + len > fileSize) {
                break;  // truncated: the write never finished
            }
            ByteBuffer body = ByteBuffer.allocate(len).order(ByteOrder.LITTLE_ENDIAN);
            channel.read(body, pos + HEADER);
            CRC32 c = new CRC32();
            c.update(body.array(), 0, len);
            if (c.getValue() != crc) {
                break;  // torn or corrupt: nothing after it can be trusted
            }
            body.flip();
            Entry e = decode(body);
            if (e.seq() >= cursor) {
                pending.addLast(e);
            }
            nextSeq = Math.max(nextSeq, e.seq() + 1);
            pos += HEADER + len;
        }
        if (pos < fileSize) {
            channel.truncate(pos);
            channel.force(true);
        }
        channel.position(pos);
        return pos;
    }

    /**
     * Appends one message (written to the OS, NOT fsynced: cheap enough for a
     * request thread). It becomes durable at the relay's next {@link #sync()}.
     */
    public synchronized long append(String topic, String key, String value) {
        long seq = nextSeq++;
        byte[] t = topic.getBytes(StandardCharsets.UTF_8);
        byte[] k = key == null ? new byte[0] : key.getBytes(StandardCharsets.UTF_8);
        byte[] v = value.getBytes(StandardCharsets.UTF_8);
        int len = 8 + 2 + t.length + 2 + k.length + v.length;
        if (len > MAX_RECORD || t.length > 0xFFFF || k.length > 0xFFFF) {
            throw new IllegalArgumentException("outbox record too large: " + len + " bytes");
        }
        ByteBuffer b = ByteBuffer.allocate(HEADER + len).order(ByteOrder.LITTLE_ENDIAN);
        b.putInt(len).putInt(0);
        b.putLong(seq).putShort((short) t.length).put(t).putShort((short) k.length).put(k).put(v);
        CRC32 c = new CRC32();
        c.update(b.array(), HEADER, len);
        b.putInt(4, (int) c.getValue());
        b.flip();
        try {
            while (b.hasRemaining()) {
                channel.write(b);
            }
        } catch (IOException e) {
            throw new UncheckedIOException("outbox append failed", e);
        }
        size += HEADER + len;
        pending.addLast(new Entry(seq, topic, key, value));
        return seq;
    }

    /** fsync: everything appended so far survives a power loss. One call covers many appends. */
    public synchronized void sync() {
        if (durableSeq == nextSeq) {
            return;
        }
        try {
            channel.force(false);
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
            Path tmp = cursorFile.resolveSibling("cursor.tmp");
            try (FileChannel ch = FileChannel.open(tmp, StandardOpenOption.CREATE,
                    StandardOpenOption.WRITE, StandardOpenOption.TRUNCATE_EXISTING)) {
                ch.write(ByteBuffer.wrap((nextUnacked + "\n").getBytes(StandardCharsets.US_ASCII)));
                ch.force(true);
            }
            try {
                Files.move(tmp, cursorFile, StandardCopyOption.REPLACE_EXISTING,
                        StandardCopyOption.ATOMIC_MOVE);
            } catch (AtomicMoveNotSupportedException e) {
                Files.move(tmp, cursorFile, StandardCopyOption.REPLACE_EXISTING);
            }
            syncDirectory(cursorFile.getParent());
            cursor = nextUnacked;
            while (!pending.isEmpty() && pending.peekFirst().seq() < cursor) {
                pending.removeFirst();
            }
            if (pending.isEmpty() && size > compactBytes && durableSeq == nextSeq) {
                // Everything is on the bus: the log content is no longer needed.
                // The cursor file (already durable) keeps the numbering.
                channel.truncate(0);
                channel.force(true);
                channel.position(0);
                size = 0;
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
        try {
            channel.close();
        } catch (IOException e) {
            throw new UncheckedIOException(e);
        }
    }

    /**
     * POSIX: a rename is durable only once the directory is fsynced. Java can
     * open a directory for that on Linux/macOS but not on Windows (NTFS
     * journals the rename itself), hence best effort.
     */
    private static void syncDirectory(Path dir) {
        try (FileChannel d = FileChannel.open(dir, StandardOpenOption.READ)) {
            d.force(true);
        } catch (IOException | UnsupportedOperationException ignored) {
            // Windows: directories cannot be opened as channels
        }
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
