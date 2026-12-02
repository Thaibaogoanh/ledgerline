package dev.stockexchange.gateway.api;

import dev.stockexchange.contracts.Side;
import jakarta.validation.constraints.NotBlank;
import jakarta.validation.constraints.NotNull;
import jakarta.validation.constraints.Positive;
import jakarta.validation.constraints.Size;

public record NewOrderRequest(
        @NotBlank @Size(max = 32) String clientOrderId,
        @Positive long accountId,
        @NotBlank @Size(max = 12) String symbol,
        @NotNull Side side,
        @Positive long price,
        @Positive long quantity
) {
}
