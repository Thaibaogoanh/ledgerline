package dev.stockexchange.gateway.edge;

import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.container.ContainerResponseContext;
import jakarta.ws.rs.container.ContainerResponseFilter;
import jakarta.ws.rs.ext.Provider;

import java.util.UUID;

/**
 * Adds OWASP-recommended security headers and request tracking to every response.
 *
 * <h3>Headers added</h3>
 * <ul>
 *   <li>{@code X-Content-Type-Options: nosniff}</li>
 *   <li>{@code X-Frame-Options: DENY}</li>
 *   <li>{@code X-XSS-Protection: 0} (modern browsers use CSP instead)</li>
 *   <li>{@code Strict-Transport-Security: max-age=31536000; includeSubDomains}</li>
 *   <li>{@code Cache-Control: no-store} (API responses should not be cached)</li>
 *   <li>{@code Content-Security-Policy: default-src 'none'}</li>
 *   <li>{@code X-Request-Id: <uuid>} — unique identifier for request tracing</li>
 *   <li>{@code X-RateLimit-Limit} / {@code X-RateLimit-Remaining} (placeholder)</li>
 * </ul>
 */
@Provider
public class SecurityHeaders implements ContainerResponseFilter {

    @Override
    public void filter(
            ContainerRequestContext requestContext,
            ContainerResponseContext responseContext
    ) {
        var headers = responseContext.getHeaders();

        // OWASP recommended headers
        headers.putSingle("X-Content-Type-Options", "nosniff");
        headers.putSingle("X-Frame-Options", "DENY");
        headers.putSingle("X-XSS-Protection", "0");
        headers.putSingle("Referrer-Policy", "strict-origin-when-cross-origin");
        headers.putSingle("Content-Security-Policy", "default-src 'none'");

        // HSTS (only meaningful over TLS, but set for when TLS is enabled)
        headers.putSingle("Strict-Transport-Security",
                "max-age=31536000; includeSubDomains");

        // Prevent caching of API responses
        headers.putSingle("Cache-Control", "no-store");
        headers.putSingle("Pragma", "no-cache");

        // Request tracking
        String requestId = requestContext.getHeaderString("X-Request-Id");
        if (requestId == null || requestId.isBlank()) {
            requestId = UUID.randomUUID().toString();
        }
        headers.putSingle("X-Request-Id", requestId);
    }
}
