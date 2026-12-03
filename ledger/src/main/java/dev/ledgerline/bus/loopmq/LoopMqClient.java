package dev.ledgerline.bus.loopmq;

import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.BusRecord;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.zip.CRC32;

/**
 * Hand-written client for the loopmq binary protocol (no library: the protocol
 * is ours, see loopmq/include/network/protocol.hpp). One TCP connection, one
 * request in flight at a time, so every method is {@code synchronized}.
 *
 * <pre>
 * request  frame: [len u32][api_key i16][version i16][correlation_id i32][payload]
 * response frame: [len u32][correlation_id i32][error i16][payload]
 * </pre>
 * Every integer is little-endian (the broker writes them byte by byte, LSB
 * first), unlike Kafka and PostgreSQL which use network order (big-endian).
 */
public final class LoopMqClient implements AutoCloseable {

    static final short API_PRODUCE = 0;
    static final short API_FETCH = 1;
    static final short API_METADATA = 3;
    static final short API_COMMIT_OFFSET = 5;
    static final short API_OFFSET_FETCH = 9;

    /** Mirrors mq::ErrorCode. */
    static final String[] ERRORS = {
        "Ok", "Timeout", "NotLeader", "TopicNotFound", "PartitionNotFound",
        "InvalidRequest", "CorruptData", "InternalError"
    };

    private static final int MAX_FRAME = 64 * 1024 * 1024;  // same cap as the broker

    /** Fetch v2 adds max_wait_ms (long-poll); v1 answers immediately. */
    static final short FETCH_VERSION_LONG_POLL = 2;

    /**
     * Longest long-poll we ask for. Must stay well below SO_TIMEOUT (30 s),
     * otherwise a legitimately parked Fetch would look like a dead broker.
     */
    public static final int MAX_WAIT_MS = 10_000;

    private final Socket socket;
    private final DataInputStream in;
    private final OutputStream out;
    private int nextCorrelationId = 1;

    public LoopMqClient(String host, int port) {
        try {
            socket = new Socket();
            socket.setTcpNoDelay(true);  // small request/response: no Nagle delay
            socket.connect(new InetSocketAddress(host, port), 5_000);
            socket.setSoTimeout(30_000);  // a broker that stops answering is an error, not a hang
            in = new DataInputStream(new BufferedInputStream(socket.getInputStream(), 64 * 1024));
            out = new BufferedOutputStream(socket.getOutputStream(), 64 * 1024);
        } catch (IOException e) {
            throw new BusException("cannot connect to loopmq at " + host + ":" + port, e);
        }
    }

    // ------------------------------------------------------------------ API

    /** Appends {@code values} to topic/partition; returns the first offset. */
    public synchronized long produce(String topic, int partition, List<byte[][]> keyValues) {
        Buf b = new Buf();
        b.str(topic).i32(partition).i32(keyValues.size());
        long now = System.currentTimeMillis();
        for (byte[][] kv : keyValues) {
            byte[] msg = encodeMessage(topic, partition, kv[0], kv[1], now);
            b.i32(msg.length).bytes(msg);
        }
        ByteBuffer r = call(API_PRODUCE, b);
        long base = r.getLong();
        int count = r.getInt();
        if (count != keyValues.size()) {
            throw new BusException("loopmq stored " + count + " of " + keyValues.size() + " records");
        }
        return base;
    }

    /** Reads up to {@code max} records starting at {@code offset}; answers immediately. */
    public List<BusRecord> fetch(String topic, int partition, long offset, int max) {
        return fetch(topic, partition, offset, max, 0);
    }

    /**
     * Long-poll: if nothing at {@code offset} is readable yet, the broker holds
     * the request (no thread on either side spins) and answers as soon as a
     * record becomes durable, or with zero records after {@code maxWaitMs}.
     */
    public synchronized List<BusRecord> fetch(String topic, int partition, long offset, int max,
                                              int maxWaitMs) {
        if (maxWaitMs < 0 || maxWaitMs > MAX_WAIT_MS) {
            throw new IllegalArgumentException("maxWaitMs must be in [0, " + MAX_WAIT_MS + "]");
        }
        Buf b = new Buf().str(topic).i32(partition).i64(offset).i32(max);
        short version = 1;
        if (maxWaitMs > 0) {
            b.i32(maxWaitMs);
            version = FETCH_VERSION_LONG_POLL;
        }
        ByteBuffer r = call(API_FETCH, version, b);
        int n = r.getInt();
        List<BusRecord> records = new ArrayList<>(n);
        for (int i = 0; i < n; i++) {
            int len = r.getInt();
            ByteBuffer msg = r.slice(r.position(), len).order(ByteOrder.LITTLE_ENDIAN);
            r.position(r.position() + len);
            records.add(decodeMessage(msg));
        }
        return records;
    }

    public synchronized void commitOffset(String group, String topic, int partition, long offset) {
        call(API_COMMIT_OFFSET, new Buf().str(group).str(topic).i32(partition).i64(offset));
    }

    /** The group's committed offset, or -1 if it never committed. */
    public synchronized long fetchCommittedOffset(String group, String topic, int partition) {
        return call(API_OFFSET_FETCH, new Buf().str(group).str(topic).i32(partition)).getLong();
    }

    /**
     * Not synchronized on purpose: a consumer thread may sit in a long-poll
     * holding the monitor for seconds; closing the socket from another thread
     * is what makes its blocked read fail right away.
     */
    @Override
    public void close() {
        try {
            socket.close();
        } catch (IOException ignored) {
            // closing: nothing useful to do
        }
    }

    // ------------------------------------------------------------ framing

    private ByteBuffer call(short apiKey, Buf payload) {
        return call(apiKey, (short) 1, payload);
    }

    private ByteBuffer call(short apiKey, short version, Buf payload) {
        int corr = nextCorrelationId++;
        byte[] body = payload.toBytes();
        ByteBuffer frame = ByteBuffer.allocate(4 + 8 + body.length).order(ByteOrder.LITTLE_ENDIAN);
        frame.putInt(8 + body.length).putShort(apiKey).putShort(version).putInt(corr).put(body);
        try {
            out.write(frame.array());
            out.flush();  // one write() syscall for the whole frame
            int len = Integer.reverseBytes(in.readInt());  // DataInputStream reads big-endian
            if (len < 6 || len > MAX_FRAME) {
                throw new BusException("bad response length " + Integer.toUnsignedString(len));
            }
            byte[] resp = new byte[len];
            in.readFully(resp);
            ByteBuffer r = ByteBuffer.wrap(resp).order(ByteOrder.LITTLE_ENDIAN);
            int gotCorr = r.getInt();
            short err = r.getShort();
            if (gotCorr != corr) {
                // The stream is out of sync: nothing after this can be trusted.
                close();
                throw new BusException("correlation id mismatch: sent " + corr + ", got " + gotCorr);
            }
            if (err != 0) {
                String name = err > 0 && err < ERRORS.length ? ERRORS[err] : "error " + err;
                throw new BusException("loopmq error " + name + " (api " + apiKey + ")");
            }
            return r;
        } catch (EOFException e) {
            close();
            throw new BusException("loopmq closed the connection", e);
        } catch (IOException e) {
            close();
            throw new BusException("loopmq I/O error: " + e.getMessage(), e);
        }
    }

    // ------------------------------------------------------- message codec

    /**
     * mq::Serialize: [total u32][crc u32][key_len u32][key][val_len u32][val]
     * [topic_len u16][topic][partition i32][offset i64][ts i64][tag_count u16].
     * total counts crc + payload; crc is CRC-32 (IEEE, same as java.util.zip)
     * over everything after the crc field. The broker assigns the real offset.
     */
    static byte[] encodeMessage(String topic, int partition, byte[] key, byte[] value, long ts) {
        byte[] t = topic.getBytes(StandardCharsets.UTF_8);
        int payloadLen = 4 + key.length + 4 + value.length + 2 + t.length + 4 + 8 + 8 + 2;
        ByteBuffer p = ByteBuffer.allocate(8 + payloadLen).order(ByteOrder.LITTLE_ENDIAN);
        p.position(8);
        p.putInt(key.length).put(key).putInt(value.length).put(value);
        p.putShort((short) t.length).put(t).putInt(partition).putLong(0).putLong(ts).putShort((short) 0);
        CRC32 crc = new CRC32();
        crc.update(p.array(), 8, payloadLen);
        p.putInt(0, 4 + payloadLen).putInt(4, (int) crc.getValue());
        return p.array();
    }

    static BusRecord decodeMessage(ByteBuffer m) {
        int total = m.getInt();
        int storedCrc = m.getInt();
        CRC32 crc = new CRC32();
        crc.update(m.slice(8, total - 4));
        if ((int) crc.getValue() != storedCrc) {
            throw new BusException("CRC mismatch in fetched record");
        }
        byte[] key = new byte[m.getInt()];
        m.get(key);
        byte[] value = new byte[m.getInt()];
        m.get(value);
        byte[] topic = new byte[Short.toUnsignedInt(m.getShort())];
        m.get(topic);
        int partition = m.getInt();
        long offset = m.getLong();
        return new BusRecord(new String(topic, StandardCharsets.UTF_8), partition, offset,
                new String(key, StandardCharsets.UTF_8), value);
    }

    /** Growable little-endian buffer for request payloads. */
    static final class Buf {
        private ByteBuffer b = ByteBuffer.allocate(256).order(ByteOrder.LITTLE_ENDIAN);

        private void room(int n) {
            if (b.remaining() < n) {
                ByteBuffer bigger = ByteBuffer.allocate(Math.max(b.capacity() * 2, b.position() + n))
                        .order(ByteOrder.LITTLE_ENDIAN);
                b.flip();
                bigger.put(b);
                b = bigger;
            }
        }

        Buf i32(int v) {
            room(4);
            b.putInt(v);
            return this;
        }

        Buf i64(long v) {
            room(8);
            b.putLong(v);
            return this;
        }

        Buf bytes(byte[] v) {
            room(v.length);
            b.put(v);
            return this;
        }

        /** u16 length + UTF-8 bytes, as BufPutStr. */
        Buf str(String s) {
            byte[] v = s.getBytes(StandardCharsets.UTF_8);
            if (v.length > 0xFFFF) {
                throw new IllegalArgumentException("string longer than 65535 bytes");
            }
            room(2 + v.length);
            b.putShort((short) v.length).put(v);
            return this;
        }

        byte[] toBytes() {
            byte[] out = new byte[b.position()];
            b.get(0, out);
            return out;
        }
    }
}
