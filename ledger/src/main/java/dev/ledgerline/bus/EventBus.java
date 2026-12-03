package dev.ledgerline.bus;

/**
 * The port the back-office uses to talk to "a log of events". Three adapters
 * implement it: {@link InMemoryEventBus} (tests), {@code LoopMqEventBus}
 * (our C++ broker) and {@code KafkaEventBus} (Kafka / Redpanda). The contract
 * test {@code EventBusContract} runs the same assertions against all three.
 *
 * <p>Semantics every adapter must give, and nothing more:
 * <ul>
 *   <li>One partition per topic (partition 0). Order is total within a topic.</li>
 *   <li>{@link #publish} returns only after the broker acknowledged the record
 *       durably, and returns the record's offset.</li>
 *   <li>A consumer of group G starts at G's committed offset, or at the
 *       beginning if G never committed.</li>
 *   <li>Delivery is at-least-once: records after the last commit are delivered
 *       again after a restart. Handlers must be idempotent.</li>
 * </ul>
 */
public interface EventBus extends AutoCloseable {

    /** Appends one record and waits for the durable acknowledgement. */
    long publish(String topic, String key, byte[] value);

    /** Opens a consumer for {@code group} positioned at its committed offset. */
    BusConsumer subscribe(String group, String topic);

    /** Short name for logs and test reports: "inmemory", "loopmq", "kafka". */
    String name();

    @Override
    void close();
}
