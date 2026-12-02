package dev.stockexchange.backoffice.outbox;

import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.kafka.core.KafkaTemplate;
import org.springframework.scheduling.annotation.Scheduled;
import org.springframework.stereotype.Component;
import org.springframework.transaction.annotation.Transactional;

import java.util.List;
import java.util.UUID;

@Component
public class OutboxPublisher {
    private final JdbcTemplate jdbcTemplate;
    private final KafkaTemplate<String, String> kafkaTemplate;

    public OutboxPublisher(
            JdbcTemplate jdbcTemplate,
            KafkaTemplate<String, String> kafkaTemplate
    ) {
        this.jdbcTemplate = jdbcTemplate;
        this.kafkaTemplate = kafkaTemplate;
    }

    @Scheduled(fixedDelayString = "${exchange.outbox.poll-delay:250ms}")
    @Transactional
    public void publishBatch() {
        List<OutboxRecord> records = jdbcTemplate.query("""
                SELECT id, aggregate_id, event_type, payload::text
                FROM outbox_events
                WHERE published_at IS NULL
                ORDER BY created_at
                LIMIT 100
                FOR UPDATE SKIP LOCKED
                """,
                (resultSet, rowNumber) -> new OutboxRecord(
                        resultSet.getObject("id", UUID.class),
                        resultSet.getString("aggregate_id"),
                        resultSet.getString("event_type"),
                        resultSet.getString("payload")
                )
        );
        for (OutboxRecord record : records) {
            kafkaTemplate.send(
                    "backoffice-events",
                    record.aggregateId(),
                    record.payload()
            ).join();
            jdbcTemplate.update("""
                    UPDATE outbox_events
                    SET published_at = now()
                    WHERE id = ?
                    """, record.id());
        }
    }

    private record OutboxRecord(
            UUID id,
            String aggregateId,
            String eventType,
            String payload
    ) {
    }
}
