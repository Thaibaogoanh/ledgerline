package dev.stockexchange.backoffice.security;

import com.fasterxml.jackson.databind.ObjectMapper;
import io.jsonwebtoken.Claims;
import io.jsonwebtoken.ExpiredJwtException;
import io.jsonwebtoken.JwtException;
import io.jsonwebtoken.Jwts;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.stereotype.Component;

import java.security.KeyFactory;
import java.security.PrivateKey;
import java.security.PublicKey;
import java.security.spec.PKCS8EncodedKeySpec;
import java.security.spec.X509EncodedKeySpec;
import java.time.Duration;
import java.time.Instant;
import java.util.Base64;
import java.util.Date;
import java.util.List;
import java.util.Map;

/**
 * JWT token provider using RSA-256 (RS256) asymmetric signing.
 *
 * <h3>Key management</h3>
 * RSA keys are provided via Base64-encoded strings in application properties:
 * <pre>
 * exchange.security.jwt.private-key=BASE64_ENCODED_PKCS8_PRIVATE_KEY
 * exchange.security.jwt.public-key=BASE64_ENCODED_X509_PUBLIC_KEY
 * </pre>
 *
 * <h3>Token structure</h3>
 * <ul>
 *   <li>{@code sub} — accountId (string)</li>
 *   <li>{@code username} — login username</li>
 *   <li>{@code roles} — list of granted authorities</li>
 *   <li>{@code iat} — issued at</li>
 *   <li>{@code exp} — expiration</li>
 * </ul>
 *
 * Generate RSA keys:
 * <pre>
 * openssl genrsa -out private.pem 2048
 * openssl rsa -in private.pem -pubout -out public.pem
 * openssl pkcs8 -topk8 -nocrypt -in private.pem -out private-pkcs8.pem
 * # Then Base64 encode the key content (without headers)
 * </pre>
 */
@Component
public class JwtTokenProvider {
    private static final Logger log = LoggerFactory.getLogger(JwtTokenProvider.class);

    private final PrivateKey privateKey;
    private final PublicKey publicKey;
    private final Duration accessTokenExpiry;
    private final Duration refreshTokenExpiry;

    public JwtTokenProvider(
            @Value("${exchange.security.jwt.private-key:}") String privateKeyBase64,
            @Value("${exchange.security.jwt.public-key:}") String publicKeyBase64,
            @Value("${exchange.security.jwt.access-token-expiry:15m}") Duration accessTokenExpiry,
            @Value("${exchange.security.jwt.refresh-token-expiry:7d}") Duration refreshTokenExpiry
    ) {
        this.privateKey = decodePrivateKey(privateKeyBase64);
        this.publicKey = decodePublicKey(publicKeyBase64);
        this.accessTokenExpiry = accessTokenExpiry;
        this.refreshTokenExpiry = refreshTokenExpiry;

        if (this.privateKey != null && this.publicKey != null) {
            log.info("JWT RSA keys loaded — access expiry: {}, refresh expiry: {}",
                    accessTokenExpiry, refreshTokenExpiry);
        } else {
            log.warn("JWT RSA keys not configured — token generation/validation disabled. "
                    + "Set exchange.security.jwt.private-key and exchange.security.jwt.public-key");
        }
    }

    /**
     * Generates an access token for the given account.
     */
    public String generateAccessToken(long accountId, String username, List<String> roles) {
        requireKeys();
        Instant now = Instant.now();
        return Jwts.builder()
                .subject(Long.toString(accountId))
                .claim("username", username)
                .claim("roles", roles)
                .issuedAt(Date.from(now))
                .expiration(Date.from(now.plus(accessTokenExpiry)))
                .signWith(privateKey, Jwts.SIG.RS256)
                .compact();
    }

    /**
     * Generates a refresh token for the given account.
     */
    public String generateRefreshToken(long accountId) {
        requireKeys();
        Instant now = Instant.now();
        return Jwts.builder()
                .subject(Long.toString(accountId))
                .claim("type", "refresh")
                .issuedAt(Date.from(now))
                .expiration(Date.from(now.plus(refreshTokenExpiry)))
                .signWith(privateKey, Jwts.SIG.RS256)
                .compact();
    }

    /**
     * Validates and parses a JWT token.
     *
     * @return the claims if valid
     * @throws JwtException if the token is invalid, expired, or tampered with
     */
    public Claims validateToken(String token) {
        requireKeys();
        return Jwts.parser()
                .verifyWith(publicKey)
                .build()
                .parseSignedClaims(token)
                .getPayload();
    }

    /**
     * Extracts the accountId from a validated token.
     */
    public long extractAccountId(String token) {
        Claims claims = validateToken(token);
        return Long.parseLong(claims.getSubject());
    }

    /**
     * Extracts roles from a validated token.
     */
    @SuppressWarnings("unchecked")
    public List<String> extractRoles(String token) {
        Claims claims = validateToken(token);
        return claims.get("roles", List.class);
    }

    /**
     * Checks if a token is expired without throwing an exception.
     */
    public boolean isExpired(String token) {
        try {
            validateToken(token);
            return false;
        } catch (ExpiredJwtException exception) {
            return true;
        } catch (JwtException exception) {
            return true;
        }
    }

    public boolean isConfigured() {
        return privateKey != null && publicKey != null;
    }

    private void requireKeys() {
        if (privateKey == null || publicKey == null) {
            throw new IllegalStateException(
                    "JWT RSA keys not configured. "
                            + "Set exchange.security.jwt.private-key and exchange.security.jwt.public-key"
            );
        }
    }

    private static PrivateKey decodePrivateKey(String base64) {
        if (base64 == null || base64.isBlank()) {
            return null;
        }
        try {
            String cleaned = base64
                    .replace("-----BEGIN PRIVATE KEY-----", "")
                    .replace("-----END PRIVATE KEY-----", "")
                    .replaceAll("\\s", "");
            byte[] keyBytes = Base64.getDecoder().decode(cleaned);
            PKCS8EncodedKeySpec spec = new PKCS8EncodedKeySpec(keyBytes);
            return KeyFactory.getInstance("RSA").generatePrivate(spec);
        } catch (Exception exception) {
            log.error("Failed to decode RSA private key: {}", exception.getMessage());
            return null;
        }
    }

    private static PublicKey decodePublicKey(String base64) {
        if (base64 == null || base64.isBlank()) {
            return null;
        }
        try {
            String cleaned = base64
                    .replace("-----BEGIN PUBLIC KEY-----", "")
                    .replace("-----END PUBLIC KEY-----", "")
                    .replaceAll("\\s", "");
            byte[] keyBytes = Base64.getDecoder().decode(cleaned);
            X509EncodedKeySpec spec = new X509EncodedKeySpec(keyBytes);
            return KeyFactory.getInstance("RSA").generatePublic(spec);
        } catch (Exception exception) {
            log.error("Failed to decode RSA public key: {}", exception.getMessage());
            return null;
        }
    }
}
