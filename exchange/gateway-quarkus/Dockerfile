# ── Stage 1: Build ─────────────────────────────────────────────────────────
FROM eclipse-temurin:21-jdk-alpine AS build
WORKDIR /workspace

# Copy Maven wrapper and POM files first for dependency caching
COPY mvnw mvnw.cmd ./
COPY .mvn .mvn
COPY pom.xml ./
COPY contracts/pom.xml contracts/
COPY matching-engine/pom.xml matching-engine/
COPY gateway-quarkus/pom.xml gateway-quarkus/

# Download dependencies (cached layer)
RUN chmod +x mvnw && \
    ./mvnw --batch-mode dependency:go-offline -pl gateway-quarkus -am -DskipTests 2>/dev/null || true

# Copy source code
COPY contracts/src contracts/src
COPY matching-engine/src matching-engine/src
COPY gateway-quarkus/src gateway-quarkus/src

# Build
RUN ./mvnw --batch-mode --no-transfer-progress package -pl gateway-quarkus -am -DskipTests

# ── Stage 2: Runtime ───────────────────────────────────────────────────────
FROM eclipse-temurin:21-jre-alpine AS runtime

# Security: non-root user
RUN addgroup -S exchange && adduser -S exchange -G exchange

WORKDIR /app

# Copy the built artifact
COPY --from=build /workspace/gateway-quarkus/target/quarkus-app/ ./quarkus-app/

# Switch to non-root user
USER exchange

# JVM tuning for containers
ENV JAVA_OPTS="-XX:+UseContainerSupport \
               -XX:MaxRAMPercentage=75.0 \
               -XX:+UseG1GC \
               -XX:+ExitOnOutOfMemoryError \
               -Djava.security.egd=file:/dev/urandom"

EXPOSE 8080 8090 8091

HEALTHCHECK --interval=15s --timeout=3s --retries=3 \
    CMD wget -q --spider http://localhost:8080/q/health/ready || exit 1

ENTRYPOINT ["sh", "-c", "java $JAVA_OPTS -jar quarkus-app/quarkus-run.jar"]
