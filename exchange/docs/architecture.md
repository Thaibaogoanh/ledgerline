# Architecture

## Runtime boundaries

```text
Retail REST / WS       Institutional FIX / binary TCP
        \                         /
         +---- Quarkus + Vert.x --+
                      |
                TradingPort
                      |
           Disruptor or Aeron ingress
                      |
       deterministic single-writer engine
          |                       |
   Aeron/archive log       async Kafka bridge
                                  |
             +--------------------+-------------------+
             |                                        |
      Kafka Streams OHLCV                     Spring back office
                                                wallet/ledger/report
```

The framework boundary is intentional:

- Quarkus owns edge protocols and connection fan-out.
- The engine imports no Quarkus, Spring, database, Redis, or Kafka API.
- Spring owns transactional business workflows and query/report models.
- Kafka and PostgreSQL are downstream of the execution decision.

## Correctness invariants

1. Price-time priority is deterministic.
2. A client order ID is never reused for the same account.
3. Executed quantity never exceeds either order's remaining quantity.
4. Wallet available and reserved balances never become negative.
5. Replay of the same ordered command log yields identical results and book state.
6. Reporting consumers are idempotent by order sequence and execution ID.

## Data ownership

| Data | Authoritative owner | Projection |
|---|---|---|
| Live order book | Matching engine memory/snapshot | Gateway L2 view |
| Commands and fills | Aeron Archive/replicated log | Kafka topics |
| Cash reservation | Wallet ledger | Wallet balance row |
| Orders/executions report | Event stream | PostgreSQL read model |
| Candles | Kafka Streams window state | `market-data-candles-1m` |

## Delivery phases

- Phase 1 is executable locally: Quarkus plus in-process Disruptor engine.
- Phase 2 switches `TradingPort` to Aeron IPC and records the ingress/egress log.
- Phase 3 runs the deterministic service in a three-node Aeron Cluster. The cluster
  deployment is a dedicated Linux topology, not a Kubernetes autoscaled workload.
