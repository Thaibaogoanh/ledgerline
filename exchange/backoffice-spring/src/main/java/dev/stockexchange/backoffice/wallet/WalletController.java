package dev.stockexchange.backoffice.wallet;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.http.HttpStatus;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.ResponseStatus;
import org.springframework.web.bind.annotation.RestController;

import java.util.List;
import java.util.Map;

@RestController
@RequestMapping("/admin/v1/wallets")
public class WalletController {
    private static final Logger log = LoggerFactory.getLogger(WalletController.class);

    private final WalletService walletService;
    private final JdbcTemplate jdbcTemplate;

    public WalletController(WalletService walletService, JdbcTemplate jdbcTemplate) {
        this.walletService = walletService;
        this.jdbcTemplate = jdbcTemplate;
    }

    // ── Wallet CRUD ──────────────────────────────────────────────────────────

    @PostMapping("/{accountId}/{currency}")
    @ResponseStatus(HttpStatus.CREATED)
    WalletBalance open(
            @PathVariable long accountId,
            @PathVariable String currency
    ) {
        return walletService.open(accountId, currency);
    }

    @GetMapping("/{accountId}/{currency}")
    WalletBalance get(
            @PathVariable long accountId,
            @PathVariable String currency
    ) {
        return walletService.get(accountId, currency);
    }

    // ── Fund operations ──────────────────────────────────────────────────────

    @PostMapping("/{accountId}/{currency}/deposit")
    WalletBalance deposit(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.deposit(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    @PostMapping("/{accountId}/{currency}/reserve")
    WalletBalance reserve(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.reserve(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    @PostMapping("/{accountId}/{currency}/release")
    WalletBalance release(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.release(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    @PostMapping("/{accountId}/{currency}/withdraw")
    WalletBalance withdraw(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.withdraw(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    // ── Settlement endpoints ─────────────────────────────────────────────────

    @PostMapping("/{accountId}/{currency}/settle-debit")
    WalletBalance settleDebit(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.settleDebit(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    @PostMapping("/{accountId}/{currency}/settle-credit")
    WalletBalance settleCredit(
            @PathVariable long accountId,
            @PathVariable String currency,
            @RequestBody FundsCommand command
    ) {
        return walletService.settleCredit(
                accountId,
                currency,
                command.amount(),
                command.reference()
        );
    }

    // ── Ledger query ─────────────────────────────────────────────────────────

    @GetMapping("/{accountId}/ledger")
    List<Map<String, Object>> ledger(
            @PathVariable long accountId,
            @RequestParam(defaultValue = "0") int offset,
            @RequestParam(defaultValue = "50") int limit
    ) {
        int safeLimit = Math.min(Math.max(limit, 1), 200);
        return jdbcTemplate.queryForList("""
                SELECT id, currency, entry_type, amount, reference, created_at
                FROM ledger_entries
                WHERE account_id = ?
                ORDER BY created_at DESC
                LIMIT ? OFFSET ?
                """,
                accountId,
                safeLimit,
                Math.max(offset, 0)
        );
    }

    // ── Exception handlers ───────────────────────────────────────────────────

    @ExceptionHandler(PessimisticLockFailedException.class)
    @ResponseStatus(HttpStatus.CONFLICT)
    ErrorResponse handleLockFailed(PessimisticLockFailedException exception) {
        log.warn("Pessimistic lock conflict: {}", exception.getMessage());
        return new ErrorResponse(
                "lock_conflict",
                exception.getMessage()
        );
    }

    @ExceptionHandler(InsufficientFundsException.class)
    @ResponseStatus(HttpStatus.UNPROCESSABLE_ENTITY)
    ErrorResponse handleInsufficientFunds(InsufficientFundsException exception) {
        return new ErrorResponse(
                "insufficient_funds",
                exception.getMessage()
        );
    }

    @ExceptionHandler(IllegalArgumentException.class)
    @ResponseStatus(HttpStatus.BAD_REQUEST)
    ErrorResponse handleBadRequest(IllegalArgumentException exception) {
        return new ErrorResponse(
                "bad_request",
                exception.getMessage()
        );
    }

    // ── DTOs ─────────────────────────────────────────────────────────────────

    public record FundsCommand(long amount, String reference) {
    }

    public record ErrorResponse(String error, String message) {
    }
}
