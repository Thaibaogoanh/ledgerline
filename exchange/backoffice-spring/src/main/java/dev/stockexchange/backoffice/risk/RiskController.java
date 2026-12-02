package dev.stockexchange.backoffice.risk;

import org.springframework.http.HttpStatus;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.ResponseStatus;
import org.springframework.web.bind.annotation.RestController;

import dev.stockexchange.backoffice.wallet.PessimisticLockFailedException;

/**
 * REST API for pre-trade risk checks. Called by the gateway before submitting
 * orders to the matching engine.
 */
@RestController
@RequestMapping("/admin/v1/risk")
public class RiskController {
    private final RiskService riskService;

    public RiskController(RiskService riskService) {
        this.riskService = riskService;
    }

    /**
     * Reserves daily quantity for an order placement.
     */
    @PostMapping("/reserve")
    RiskReserveResponse reserve(@RequestBody RiskReserveRequest request) {
        long total = riskService.reserveDailyQuantity(
                request.accountId(),
                request.symbol(),
                request.quantity()
        );
        return new RiskReserveResponse(true, total);
    }

    /**
     * Releases daily quantity on order cancel or rejection.
     */
    @PostMapping("/release")
    RiskReserveResponse release(@RequestBody RiskReserveRequest request) {
        long total = riskService.releaseDailyQuantity(
                request.accountId(),
                request.symbol(),
                request.quantity()
        );
        return new RiskReserveResponse(true, total);
    }

    /**
     * Reads current daily quantity (non-locking, for monitoring).
     */
    @GetMapping("/current")
    RiskReserveResponse current(long accountId, String symbol) {
        long total = riskService.currentDailyQuantity(accountId, symbol);
        return new RiskReserveResponse(true, total);
    }

    // ── Exception handlers ───────────────────────────────────────────────────

    @ExceptionHandler(RiskLimitExceededException.class)
    @ResponseStatus(HttpStatus.UNPROCESSABLE_ENTITY)
    ErrorResponse handleRiskExceeded(RiskLimitExceededException exception) {
        return new ErrorResponse("risk_limit_exceeded", exception.getMessage());
    }

    @ExceptionHandler(PessimisticLockFailedException.class)
    @ResponseStatus(HttpStatus.CONFLICT)
    ErrorResponse handleLockFailed(PessimisticLockFailedException exception) {
        return new ErrorResponse("lock_conflict", exception.getMessage());
    }

    // ── DTOs ─────────────────────────────────────────────────────────────────

    public record RiskReserveRequest(long accountId, String symbol, long quantity) {
    }

    public record RiskReserveResponse(boolean approved, long currentTotal) {
    }

    public record ErrorResponse(String error, String message) {
    }
}
