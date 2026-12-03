package dev.ledgerline.settlement;

import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.InMemoryEventBus;

/** Pipeline on the in-process bus (the database is still a real loopdb). */
class InMemoryPipelineTest extends SettlementPipelineContract {

    private final InMemoryEventBus backend = new InMemoryEventBus();

    @Override
    protected EventBus connect() {
        return new EventBus() {
            @Override
            public long publish(String topic, String key, byte[] value) {
                return backend.publish(topic, key, value);
            }

            @Override
            public BusConsumer subscribe(String group, String topic) {
                return backend.subscribe(group, topic);
            }

            @Override
            public String name() {
                return backend.name();
            }

            @Override
            public void close() {}
        };
    }
}
