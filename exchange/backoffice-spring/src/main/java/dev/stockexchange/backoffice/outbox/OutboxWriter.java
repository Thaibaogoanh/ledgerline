package dev.stockexchange.backoffice.outbox;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Component;

import java.util.UUID;

@Component
public class OutboxWriter {
    private final JdbcTemplate jdbcTemplate;
    private final ObjectMapper objectMapper;

    public OutboxWriter(JdbcTemplate jdbcTemplate, ObjectMapper objectMapper) {
        this.jdbcTemplate = jdbcTemplate;
        this.objectMapper = objectMapper;
    }

    public void append(
            String aggregateType,
            String aggregateId,
            String eventType,
            Object payload
    ) {
        try {
            jdbcTemplate.update("""
                    INSERT INTO outbox_events(
                        id, aggregate_type, aggregate_id, event_type, payload
                    ) VALUES (?, ?, ?, ?, ?::jsonb)
                    """,
                    UUID.randomUUID(),
                    aggregateType,
                    aggregateId,
                    eventType,
                    objectMapper.writeValueAsString(payload)
            );
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException("Cannot serialize outbox event", exception);
        }
    }
}
