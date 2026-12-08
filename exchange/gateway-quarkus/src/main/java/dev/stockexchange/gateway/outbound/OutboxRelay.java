package dev.stockexchange.gateway.outbound;

import java.util.List;

/**
 * Moves entries from the {@link FileOutbox} to the bus, in order:
 *
 * <pre>
 *   sync()                    every appended entry is on disk first
 *   batch = pending(max)
 *   send all, wait for EVERY acknowledgement
 *   markPublished(last + 1)   only now: the cursor never passes an un-ACKed entry
 * </pre>
 *
 * If any send fails, nothing is marked and the whole batch is sent again next
 * time (the ones that did reach the bus become duplicates: at-least-once).
 * The relay is single-threaded on purpose: one sender keeps bus order equal
 * to outbox order.
 */
public final class OutboxRelay {

    /** Sends a batch and returns only when the bus acknowledged all of it; throws otherwise. */
    @FunctionalInterface
    public interface Sender {
        void sendAndAwait(List<FileOutbox.Entry> batch) throws Exception;
    }

    private final FileOutbox outbox;
    private final Sender sender;
    private final int batchSize;
    private long published;
    private long failures;
    private volatile Throwable lastError;

    public OutboxRelay(FileOutbox outbox, Sender sender, int batchSize) {
        this.outbox = outbox;
        this.sender = sender;
        this.batchSize = batchSize;
    }

    /**
     * One round. Returns how many entries were acknowledged (0 if there was
     * nothing to do), or -1 if the bus refused the batch.
     */
    public int runOnce() {
        outbox.sync();
        List<FileOutbox.Entry> batch = outbox.pending(batchSize);
        if (batch.isEmpty()) {
            return 0;
        }
        try {
            sender.sendAndAwait(batch);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            failures++;
            lastError = e;
            return -1;
        } catch (Exception e) {
            failures++;
            lastError = e;
            return -1;
        }
        outbox.markPublished(batch.get(batch.size() - 1).seq() + 1);
        published += batch.size();
        return batch.size();
    }

    public long published() {
        return published;
    }

    public long failures() {
        return failures;
    }

    /** Why the last failed round failed (null if none failed yet): for the operator's log. */
    public Throwable lastError() {
        return lastError;
    }
}
