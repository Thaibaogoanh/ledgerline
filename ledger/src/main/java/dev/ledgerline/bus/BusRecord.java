package dev.ledgerline.bus;

import java.nio.charset.StandardCharsets;

/** One record of a topic. {@code value} is opaque bytes; the bus never parses it. */
public record BusRecord(String topic, int partition, long offset, String key, byte[] value) {

    public String valueAsString() {
        return new String(value, StandardCharsets.UTF_8);
    }
}
