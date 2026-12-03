package dev.ledgerline.bus;

import dev.ledgerline.bus.kafka.KafkaEventBus;
import dev.ledgerline.bus.loopmq.LoopMqEventBus;

/**
 * Picks the adapter from one setting, so switching broker is configuration,
 * not code:
 * <pre>
 *   inmemory:
 *   loopmq://127.0.0.1:9092
 *   kafka://127.0.0.1:19092      (Kafka or Redpanda)
 * </pre>
 */
public final class EventBuses {
    private EventBuses() {}

    public static EventBus open(String uri) {
        if (uri.equals("inmemory:")) {
            return new InMemoryEventBus();
        }
        if (uri.startsWith("loopmq://")) {
            String hp = uri.substring("loopmq://".length());
            int colon = hp.lastIndexOf(':');
            if (colon < 0) {
                throw new IllegalArgumentException("expected loopmq://host:port, got " + uri);
            }
            return new LoopMqEventBus(hp.substring(0, colon), Integer.parseInt(hp.substring(colon + 1)));
        }
        if (uri.startsWith("kafka://")) {
            return new KafkaEventBus(uri.substring("kafka://".length()));
        }
        throw new IllegalArgumentException("unknown bus " + uri + " (inmemory: | loopmq://h:p | kafka://h:p)");
    }
}
