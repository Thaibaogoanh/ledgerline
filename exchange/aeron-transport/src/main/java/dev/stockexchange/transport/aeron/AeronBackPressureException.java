package dev.stockexchange.transport.aeron;

public final class AeronBackPressureException extends RuntimeException {
    public AeronBackPressureException(long publicationResult) {
        super("Aeron publication remained back pressured: " + publicationResult);
    }
}
