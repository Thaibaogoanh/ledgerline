package dev.stockexchange.gateway.api;

import jakarta.validation.constraints.NotBlank;
import jakarta.validation.constraints.Positive;
import jakarta.validation.constraints.Size;

public record CancelOrderRequest(
        @Positive long accountId,
        @NotBlank @Size(max = 12) String symbol
) {
}
