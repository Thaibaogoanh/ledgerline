# Gateway benchmark lab

All adapters execute the same `BenchmarkHandler` and JSON contract:

- Quarkus REST on port `9101`
- Raw Vert.x Web on port `9102`
- Spring WebFlux on port `9103`

Do not run the three processes together during a serious measurement. Pin one process
at a time to the same CPU set, use the same JVM flags, warm-up duration, request body,
connection count, and load generator.

Example payload:

```json
{
  "clientOrderId": "load-${counter}",
  "accountId": 1,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 10000,
  "quantity": 1
}
```

Record throughput, p50/p95/p99/p99.9, RSS, allocation rate, GC pauses, hardware,
kernel, JDK, JVM flags, and commit SHA under `benchmark-results/`.
