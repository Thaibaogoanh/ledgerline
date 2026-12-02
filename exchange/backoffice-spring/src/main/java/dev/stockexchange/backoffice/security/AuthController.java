package dev.stockexchange.backoffice.security;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.http.HttpStatus;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.security.crypto.password.PasswordEncoder;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.ResponseStatus;
import org.springframework.web.bind.annotation.RestController;

import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * Authentication controller providing login, token refresh, and user registration.
 *
 * <h3>Endpoints</h3>
 * <ul>
 *   <li>{@code POST /api/v1/auth/login} — authenticate and receive JWT tokens</li>
 *   <li>{@code POST /api/v1/auth/refresh} — exchange a refresh token for new tokens</li>
 *   <li>{@code POST /api/v1/auth/register} — create a new account (demo)</li>
 * </ul>
 */
@RestController
@RequestMapping("/api/v1/auth")
public class AuthController {
    private static final Logger log = LoggerFactory.getLogger(AuthController.class);

    private final JdbcTemplate jdbcTemplate;
    private final PasswordEncoder passwordEncoder;
    private final JwtTokenProvider jwtTokenProvider;

    public AuthController(
            JdbcTemplate jdbcTemplate,
            PasswordEncoder passwordEncoder,
            JwtTokenProvider jwtTokenProvider
    ) {
        this.jdbcTemplate = jdbcTemplate;
        this.passwordEncoder = passwordEncoder;
        this.jwtTokenProvider = jwtTokenProvider;
    }

    /**
     * Authenticates a user and returns JWT access + refresh tokens.
     */
    @PostMapping("/login")
    public TokenResponse login(@RequestBody LoginRequest request) {
        Map<String, Object> account = findAccountByUsername(request.username());
        if (account == null) {
            throw new AuthenticationFailedException("Invalid credentials");
        }

        String storedHash = (String) account.get("password_hash");
        if (!passwordEncoder.matches(request.password(), storedHash)) {
            log.warn("Failed login attempt for username: {}", request.username());
            throw new AuthenticationFailedException("Invalid credentials");
        }

        String status = (String) account.get("status");
        if (!"ACTIVE".equals(status)) {
            throw new AuthenticationFailedException("Account is " + status);
        }

        long accountId = ((Number) account.get("id")).longValue();
        String rolesStr = (String) account.get("roles");
        List<String> roles = Arrays.asList(rolesStr.split(","));
        String username = (String) account.get("username");

        String accessToken = jwtTokenProvider.generateAccessToken(accountId, username, roles);
        String refreshToken = jwtTokenProvider.generateRefreshToken(accountId);

        log.info("Login successful for user: {} (accountId={})", username, accountId);

        // Audit log
        auditLog(accountId, "LOGIN", "auth", null);

        return new TokenResponse(accessToken, refreshToken, "Bearer");
    }

    /**
     * Refreshes an access token using a valid refresh token.
     */
    @PostMapping("/refresh")
    public TokenResponse refresh(@RequestBody RefreshRequest request) {
        try {
            var claims = jwtTokenProvider.validateToken(request.refreshToken());
            String type = claims.get("type", String.class);
            if (!"refresh".equals(type)) {
                throw new AuthenticationFailedException("Invalid token type");
            }

            long accountId = Long.parseLong(claims.getSubject());
            Map<String, Object> account = findAccountById(accountId);
            if (account == null || !"ACTIVE".equals(account.get("status"))) {
                throw new AuthenticationFailedException("Account not active");
            }

            String username = (String) account.get("username");
            String rolesStr = (String) account.get("roles");
            List<String> roles = Arrays.asList(rolesStr.split(","));

            String accessToken = jwtTokenProvider.generateAccessToken(accountId, username, roles);
            String refreshToken = jwtTokenProvider.generateRefreshToken(accountId);

            return new TokenResponse(accessToken, refreshToken, "Bearer");
        } catch (AuthenticationFailedException exception) {
            throw exception;
        } catch (Exception exception) {
            throw new AuthenticationFailedException("Invalid or expired refresh token");
        }
    }

    /**
     * Registers a new account (for demo/development purposes).
     */
    @PostMapping("/register")
    @ResponseStatus(HttpStatus.CREATED)
    public RegisterResponse register(@RequestBody RegisterRequest request) {
        // Check if username already exists
        Map<String, Object> existing = findAccountByUsername(request.username());
        if (existing != null) {
            throw new IllegalArgumentException("Username already taken");
        }

        String passwordHash = passwordEncoder.encode(request.password());

        jdbcTemplate.update("""
                INSERT INTO accounts(id, username, password_hash, email, roles)
                VALUES (?, ?, ?, ?, ?)
                """,
                request.accountId(),
                request.username(),
                passwordHash,
                request.email(),
                "ROLE_TRADER"
        );

        auditLog(request.accountId(), "REGISTER", "auth", null);

        log.info("Account registered: {} (id={})", request.username(), request.accountId());
        return new RegisterResponse(request.accountId(), request.username(), "ROLE_TRADER");
    }

    // ── Helpers ──────────────────────────────────────────────────────────────

    private Map<String, Object> findAccountByUsername(String username) {
        var results = jdbcTemplate.queryForList("""
                SELECT id, username, password_hash, roles, status
                FROM accounts WHERE username = ?
                """, username);
        return results.isEmpty() ? null : results.getFirst();
    }

    private Map<String, Object> findAccountById(long accountId) {
        var results = jdbcTemplate.queryForList("""
                SELECT id, username, password_hash, roles, status
                FROM accounts WHERE id = ?
                """, accountId);
        return results.isEmpty() ? null : results.getFirst();
    }

    private void auditLog(Long accountId, String action, String resource, String details) {
        jdbcTemplate.update("""
                INSERT INTO audit_log(account_id, action, resource, details)
                VALUES (?, ?, ?, ?::jsonb)
                """, accountId, action, resource, details);
    }

    // ── Exception handlers ───────────────────────────────────────────────────

    @ExceptionHandler(AuthenticationFailedException.class)
    @ResponseStatus(HttpStatus.UNAUTHORIZED)
    ErrorResponse handleAuthFailed(AuthenticationFailedException exception) {
        return new ErrorResponse("authentication_failed", exception.getMessage());
    }

    @ExceptionHandler(IllegalArgumentException.class)
    @ResponseStatus(HttpStatus.BAD_REQUEST)
    ErrorResponse handleBadRequest(IllegalArgumentException exception) {
        return new ErrorResponse("bad_request", exception.getMessage());
    }

    // ── DTOs ─────────────────────────────────────────────────────────────────

    public record LoginRequest(String username, String password) {}
    public record RefreshRequest(String refreshToken) {}
    public record RegisterRequest(long accountId, String username, String password, String email) {}
    public record TokenResponse(String accessToken, String refreshToken, String tokenType) {}
    public record RegisterResponse(long accountId, String username, String roles) {}
    public record ErrorResponse(String error, String message) {}

    public static class AuthenticationFailedException extends RuntimeException {
        public AuthenticationFailedException(String message) {
            super(message);
        }
    }
}
