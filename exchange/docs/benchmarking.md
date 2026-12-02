# Benchmarking protocol

Performance numbers are accepted only when the run records:

- CPU model, core count, SMT and power governor
- RAM, kernel, NIC and storage
- JDK distribution/version, GC and complete JVM flags
- Git commit and clean/dirty status
- warm-up duration, measurement duration, load shape and payload
- p50, p95, p99, p99.9, max, throughput, allocation/op and GC pauses

## Engine JMH

```bash
./mvnw -pl matching-engine -am package -DskipTests
./mvnw -pl matching-engine exec:java \
  -Dexec.mainClass=org.openjdk.jmh.Main \
  -Dexec.args=MatchingEngineBenchmark
```

On Windows use the Maven-built classpath or run from the IDE. Serious results must be
collected on Linux with CPU affinity and `AlwaysPreTouch`.

## Gateway comparison

Run one adapter at a time from `gateway-benchmark-lab`, then use the same k6 scenario
and arrival rate. The three adapters call the same handler; do not add adapter-specific
validation or persistence during a comparison.

## Target

The portfolio target is at least 250k engine commands/s and engine p99 below 1 ms on
a dedicated eight-core Linux host. This repository does not assert that target until
a reproducible report is committed under `benchmark-results/`.
