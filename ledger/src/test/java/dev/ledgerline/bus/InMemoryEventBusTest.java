package dev.ledgerline.bus;

/** The contract against the reference implementation. Always runs. */
class InMemoryEventBusTest extends EventBusContract {

    private final InMemoryEventBus backend = new InMemoryEventBus();

    @Override
    protected EventBus connect() {
        // Every "connection" shares the one in-process backend.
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
