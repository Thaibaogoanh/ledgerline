# ADR 0002: Kafka stays off the trading hot path

Status: accepted

## Decision

Kafka receives order results and executions through an asynchronous bridge after the
matching decision. It is not the sequencer between gateway and engine.

## Consequences

- Kafka outages do not stop matching.
- Aeron Archive/cluster log must remain the source for downstream replay.
- The bridge has a bounded queue and reports rejected publications; operators replay
  the missing range from the archive using sequence numbers.
- Reporting and candles may lag but cannot change matching output.
