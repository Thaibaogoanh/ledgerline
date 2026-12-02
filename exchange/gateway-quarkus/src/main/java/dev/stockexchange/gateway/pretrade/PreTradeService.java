package dev.stockexchange.gateway.pretrade;

import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.Side;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.ws.rs.WebApplicationException;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.eclipse.microprofile.rest.client.inject.RestClient;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Pre-trade orchestrator that enforces risk limits and reserves funds/positions
 * <b>before</b> an order is submitted to the matching engine.
 *
 * <h3>Flow for BUY orders</h3>
 * <ol>
 *   <li>Check/reserve daily risk quantity</li>
 *   <li>Reserve cash: {@code price × quantity} from buyer's wallet</li>
 *   <li>If either fails → reject the order immediately</li>
 * </ol>
 *
 * <h3>Flow for SELL orders</h3>
 * <ol>
 *   <li>Check/reserve daily risk quantity</li>
 *   <li>Position reservation will be added in a future phase</li>
 * </ol>
 *
 * <h3>Compensation on failure</h3>
 * If the matching engine rejects the order (e.g., duplicate), the caller must
 * invoke {@link #compensate(NewOrderCommand)} to release risk and funds.
 */
@ApplicationScoped
public class PreTradeService {
    private static final Logger log = LoggerFactory.getLogger(PreTradeService.class);

    /** Default trading currency. */
    private static final String DEFAULT_CURRENCY = "USD";

    @Inject
    @RestClient
    PreTradeClient preTradeClient;

    @Inject
    @ConfigProperty(name = "gateway.pretrade.enabled", defaultValue = "false")
    boolean enabled;

    /**
     * Validates and reserves resources for the given order command.
     *
     * @throws PreTradeRejectedException if risk or wallet check fails
     */
    public void checkAndReserve(NewOrderCommand command) {
        if (!enabled) {
            log.debug("Pre-trade checks disabled, skipping for order {}", command.clientOrderId());
            return;
        }

        try {
            // Step 1: Reserve daily risk quantity
            preTradeClient.reserveRisk(new PreTradeClient.RiskReserveRequest(
                    command.accountId(),
                    command.symbol(),
                    command.quantity()
            ));
            log.debug("Risk reserved for order {}: account={} symbol={} qty={}",
                    command.clientOrderId(), command.accountId(), command.symbol(), command.quantity());

            // Step 2: Reserve funds (BUY only — cash reservation)
            if (command.side() == Side.BUY) {
                long reserveAmount = command.price() * command.quantity();
                preTradeClient.reserveFunds(
                        command.accountId(),
                        DEFAULT_CURRENCY,
                        new PreTradeClient.FundsCommand(reserveAmount, command.clientOrderId())
                );
                log.debug("Funds reserved for BUY order {}: amount={}",
                        command.clientOrderId(), reserveAmount);
            }
            // SELL: position reservation will be added in a future phase

        } catch (WebApplicationException exception) {
            int status = exception.getResponse().getStatus();
            String body = readErrorBody(exception);
            log.warn("Pre-trade rejected for order {}: HTTP {} — {}",
                    command.clientOrderId(), status, body);

            // Compensate any partial reservation
            compensateSafe(command);

            throw new PreTradeRejectedException(
                    command.clientOrderId(),
                    "Pre-trade check failed: " + body
            );
        } catch (Exception exception) {
            log.error("Pre-trade service unavailable for order {}: {}",
                    command.clientOrderId(), exception.getMessage(), exception);

            compensateSafe(command);

            throw new PreTradeRejectedException(
                    command.clientOrderId(),
                    "Pre-trade service unavailable"
            );
        }
    }

    /**
     * Releases any reserved resources after an order is rejected by the engine.
     */
    public void compensate(NewOrderCommand command) {
        if (!enabled) {
            return;
        }
        compensateSafe(command);
    }

    private void compensateSafe(NewOrderCommand command) {
        try {
            // Release risk reservation
            preTradeClient.releaseRisk(new PreTradeClient.RiskReserveRequest(
                    command.accountId(),
                    command.symbol(),
                    command.quantity()
            ));
        } catch (Exception exception) {
            log.error("Failed to release risk for order {}: {}",
                    command.clientOrderId(), exception.getMessage());
        }

        if (command.side() == Side.BUY) {
            try {
                long reserveAmount = command.price() * command.quantity();
                preTradeClient.releaseFunds(
                        command.accountId(),
                        DEFAULT_CURRENCY,
                        new PreTradeClient.FundsCommand(reserveAmount, command.clientOrderId())
                );
            } catch (Exception exception) {
                log.error("Failed to release funds for order {}: {}",
                        command.clientOrderId(), exception.getMessage());
            }
        }
    }

    private static String readErrorBody(WebApplicationException exception) {
        try {
            return exception.getResponse().readEntity(String.class);
        } catch (Exception ignored) {
            return exception.getMessage();
        }
    }
}
