package dev.stockexchange.backoffice.settlement;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.stockexchange.contracts.Execution;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.kafka.annotation.KafkaListener;
import org.springframework.stereotype.Component;

/**
 * Kafka consumer that processes executions from the {@code trading-executions}
 * topic and triggers settlement.
 *
 * <p>Idempotency is guaranteed by the {@link SettlementService} — re-processing
 * the same execution ID is a no-op.</p>
 */
@Component
public class SettlementConsumer {
    private static final Logger log = LoggerFactory.getLogger(SettlementConsumer.class);

    private final ObjectMapper objectMapper;
    private final SettlementService settlementService;

    public SettlementConsumer(
            ObjectMapper objectMapper,
            SettlementService settlementService
    ) {
        this.objectMapper = objectMapper;
        this.settlementService = settlementService;
    }

    @KafkaListener(
            topics = "trading-executions",
            groupId = "backoffice-settlement"
    )
    public void consume(String payload) {
        Execution execution = parse(payload);

        try {
            boolean settled = settlementService.settleExecution(
                    execution.executionId(),
                    execution.buyAccountId(),
                    execution.sellAccountId(),
                    execution.symbol(),
                    execution.price(),
                    execution.quantity()
            );
            if (settled) {
                log.info("Settled execution {}: {} {}@{} buyer={} seller={}",
                        execution.executionId(),
                        execution.symbol(),
                        execution.quantity(),
                        execution.price(),
                        execution.buyAccountId(),
                        execution.sellAccountId());
            }
        } catch (Exception exception) {
            log.error("Failed to settle execution {}: {}",
                    execution.executionId(), exception.getMessage(), exception);
            // Re-throw to let Kafka retry (based on consumer retry config)
            throw new RuntimeException("Settlement failed for execution " + execution.executionId(), exception);
        }
    }

    private Execution parse(String payload) {
        try {
            return objectMapper.readValue(payload, Execution.class);
        } catch (JsonProcessingException exception) {
            throw new IllegalArgumentException(
                    "Invalid trading-executions payload", exception
            );
        }
    }
}
