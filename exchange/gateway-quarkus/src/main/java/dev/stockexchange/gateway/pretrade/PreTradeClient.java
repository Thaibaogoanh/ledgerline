package dev.stockexchange.gateway.pretrade;

import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.Consumes;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.core.MediaType;
import org.eclipse.microprofile.rest.client.inject.RegisterRestClient;

/**
 * MicroProfile REST Client that calls the backoffice-spring risk and wallet APIs
 * for pre-trade validation before an order reaches the matching engine.
 *
 * <p>Configured via {@code application.properties}:
 * <pre>
 * quarkus.rest-client.backoffice-api.url=http://localhost:8082
 * quarkus.rest-client.backoffice-api.connect-timeout=500
 * quarkus.rest-client.backoffice-api.read-timeout=1000
 * </pre>
 */
@RegisterRestClient(configKey = "backoffice-api")
@Consumes(MediaType.APPLICATION_JSON)
@Produces(MediaType.APPLICATION_JSON)
public interface PreTradeClient {

    // ── Risk ─────────────────────────────────────────────────────────────────

    @POST
    @Path("/admin/v1/risk/reserve")
    RiskReserveResponse reserveRisk(RiskReserveRequest request);

    @POST
    @Path("/admin/v1/risk/release")
    RiskReserveResponse releaseRisk(RiskReserveRequest request);

    // ── Wallet ───────────────────────────────────────────────────────────────

    @POST
    @Path("/admin/v1/wallets/{accountId}/{currency}/reserve")
    WalletResponse reserveFunds(
            @jakarta.ws.rs.PathParam("accountId") long accountId,
            @jakarta.ws.rs.PathParam("currency") String currency,
            FundsCommand command
    );

    @POST
    @Path("/admin/v1/wallets/{accountId}/{currency}/release")
    WalletResponse releaseFunds(
            @jakarta.ws.rs.PathParam("accountId") long accountId,
            @jakarta.ws.rs.PathParam("currency") String currency,
            FundsCommand command
    );

    // ── DTOs ─────────────────────────────────────────────────────────────────

    record RiskReserveRequest(long accountId, String symbol, long quantity) {
    }

    record RiskReserveResponse(boolean approved, long currentTotal) {
    }

    record FundsCommand(long amount, String reference) {
    }

    record WalletResponse(long accountId, String currency, long available, long reserved) {
    }
}
