# ── Stage 1: Build ─────────────────────────────────────────────────────────
FROM eclipse-temurin:21-jdk-alpine AS build
WORKDIR /workspace

# Copy Maven wrapper and POM files first for dependency caching
COPY mvnw mvnw.cmd ./
COPY .mvn .mvn
COPY pom.xml ./
COPY contracts/pom.xml contracts/
COPY backoffice-spring/pom.xml backoffice-spring/

# Download dependencies (cached layer)
RUN chmod +x mvnw && \
    ./mvnw --batch-mode dependency:go-offline -pl backoffice-spring -am -DskipTests 2>/dev/null || true

# Copy source code
COPY contracts/src contracts/src
COPY backoffice-spring/src backoffice-spring/src

# Build with layered JAR support
RUN ./mvnw --batch-mode --no-transfer-progress package -pl backoffice-spring -am -DskipTests

# Extract Spring Boot layered JAR for optimal Docker layer caching
RUN mkdir -p /extracted && \
    java -Djarmode=tools -jar backoffice-spring/target/*.jar extract --destination /extracted

# ── Stage 2: Runtime ───────────────────────────────────────────────────────
FROM eclipse-temurin:21-jre-alpine AS runtime

# Security: non-root user
RUN addgroup -S exchange && adduser -S exchange -G exchange

WORKDIR /app

# Copy extracted layers (dependencies change less often → better caching)
COPY --from=build /extracted/dependencies/ ./
COPY --from=build /extracted/spring-boot-loader/ ./
COPY --from=build /extracted/snapshot-dependencies/ ./
COPY --from=build /extracted/application/ ./

# Switch to non-root user
USER exchange

# JVM tuning for containers
ENV JAVA_OPTS="-XX:+UseContainerSupport \
               -XX:MaxRAMPercentage=75.0 \
               -XX:+UseG1GC \
               -XX:+ExitOnOutOfMemoryError \
               -Djava.security.egd=file:/dev/urandom"

EXPOSE 8082

HEALTHCHECK --interval=15s --timeout=3s --retries=3 \
    CMD wget -q --spider http://localhost:8082/actuator/health/readiness || exit 1

ENTRYPOINT ["sh", "-c", "java $JAVA_OPTS org.springframework.boot.loader.launch.JarLauncher"]
