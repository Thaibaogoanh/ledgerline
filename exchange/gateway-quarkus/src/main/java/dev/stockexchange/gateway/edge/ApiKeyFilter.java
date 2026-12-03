package dev.stockexchange.gateway.edge;

import io.jsonwebtoken.Claims;
import io.jsonwebtoken.Jwts;
import jakarta.annotation.Priority;
import jakarta.inject.Inject;
import jakarta.ws.rs.Priorities;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.container.ContainerRequestFilter;
import jakarta.ws.rs.core.Response;
import jakarta.ws.rs.ext.Provider;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.nio.charset.StandardCharsets;
import java.security.KeyFactory;
import java.security.MessageDigest;
import java.security.PublicKey;
import java.security.spec.X509EncodedKeySpec;
import java.util.Base64;
import java.util.Optional;

/**
 * Authentication filter supporting both API key and JWT Bearer token.
 *
 * <h3>Authentication methods (tried in order)</h3>
 * <ol>
 *   <li>{@code Authorization: Bearer <jwt>} — JWT RS256 validation using public key</li>
 *   <li>{@code X-API-Key: <key>} — constant-time API key comparison (legacy/service-to-service)</li>
 * </ol>
 *
 * <p>When JWT is used, the verified {@code accountId} is placed in the request
 * property {@code authenticated.accountId} for downstream resources.</p>
 */
@Provider
@Priority(Priorities.AUTHENTICATION)
public class ApiKeyFilter implements ContainerRequestFilter {
    private static final Logger log = LoggerFactory.getLogger(ApiKeyFilter.class);
    private static final String API_KEY_HEADER = "X-API-Key";
    private static final String BEARER_PREFIX = "Bearer ";

    @Inject
    @ConfigProperty(name = "gateway.auth.enabled")
    boolean enabled;

    @Inject
    @ConfigProperty(name = "gateway.auth.api-key")
    String apiKey;

    @Inject
    @ConfigProperty(name = "gateway.auth.jwt-public-key")
    Optional<String> jwtPublicKey;   // SmallRye treats "" as missing: a plain String fails to inject

    private volatile PublicKey cachedPublicKey;

    @Override
    public void filter(ContainerRequestContext context) {
        if (!enabled
                || context.getUriInfo().getPath().startsWith("q/")) {
            return;
        }

        // Try JWT first
        String authHeader = context.getHeaderString("Authorization");
        if (authHeader != null && authHeader.startsWith(BEARER_PREFIX)) {
            String token = authHeader.substring(BEARER_PREFIX.length());
            if (validateJwt(token, context)) {
                return;
            }
            context.abortWith(Response.status(Response.Status.UNAUTHORIZED)
                    .entity(new ErrorResponse("invalid_jwt_token"))
                    .build());
            return;
        }

        // Fall back to API key
        String supplied = context.getHeaderString(API_KEY_HEADER);
        if (supplied != null && constantTimeEquals(supplied, apiKey)) {
            return;
        }

        context.abortWith(Response.status(Response.Status.UNAUTHORIZED)
                .entity(new ErrorResponse("invalid_api_key"))
                .build());
    }

    private boolean validateJwt(String token, ContainerRequestContext context) {
        PublicKey publicKey = getPublicKey();
        if (publicKey == null) {
            log.warn("JWT validation requested but no public key configured");
            return false;
        }

        try {
            Claims claims = Jwts.parser()
                    .verifyWith(publicKey)
                    .build()
                    .parseSignedClaims(token)
                    .getPayload();

            String accountId = claims.getSubject();
            context.setProperty("authenticated.accountId", Long.parseLong(accountId));
            context.setProperty("authenticated.username", claims.get("username", String.class));

            return true;
        } catch (Exception exception) {
            log.debug("JWT validation failed: {}", exception.getMessage());
            return false;
        }
    }

    private PublicKey getPublicKey() {
        if (cachedPublicKey != null) {
            return cachedPublicKey;
        }
        String jwtPublicKeyBase64 = jwtPublicKey.orElse("");
        if (jwtPublicKeyBase64.isBlank()) {
            return null;
        }
        try {
            String cleaned = jwtPublicKeyBase64
                    .replace("-----BEGIN PUBLIC KEY-----", "")
                    .replace("-----END PUBLIC KEY-----", "")
                    .replaceAll("\\s", "");
            byte[] keyBytes = Base64.getDecoder().decode(cleaned);
            X509EncodedKeySpec spec = new X509EncodedKeySpec(keyBytes);
            cachedPublicKey = KeyFactory.getInstance("RSA").generatePublic(spec);
            return cachedPublicKey;
        } catch (Exception exception) {
            log.error("Failed to decode JWT public key: {}", exception.getMessage());
            return null;
        }
    }

    private static boolean constantTimeEquals(String left, String right) {
        return MessageDigest.isEqual(
                left.getBytes(StandardCharsets.UTF_8),
                right.getBytes(StandardCharsets.UTF_8)
        );
    }

    public record ErrorResponse(String error) {
    }
}
