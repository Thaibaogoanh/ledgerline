package dev.ledgerline.bus;

import java.time.Duration;
import java.util.List;

/** A single-partition consumer with explicit offset commits. Not thread-safe. */
public interface BusConsumer extends AutoCloseable {

    /**
     * Returns up to {@code maxRecords} records starting at {@link #position()},
     * waiting at most {@code timeout} for the first one. Empty list on timeout.
     * Advances the position past the returned records (in memory only).
     */
    List<BusRecord> poll(Duration timeout, int maxRecords);

    /** Offset of the next record {@link #poll} will return. */
    long position();

    /**
     * Durably stores {@code nextOffset} as the group's position: after a crash,
     * a new consumer of the group resumes there. Call it only AFTER the effects
     * of every record below {@code nextOffset} are themselves durable.
     */
    void commit(long nextOffset);

    /** The group's committed offset as the broker knows it, or -1 if none. */
    long committed();

    @Override
    void close();
}
