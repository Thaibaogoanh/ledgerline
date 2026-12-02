# HA and chaos runbook

## Aeron cluster target

- Three voting nodes on three Linux hosts/failure domains.
- One deterministic clustered service per node.
- Aeron Archive persists the replicated log on fast local storage.
- Snapshot interval is selected from measured replay speed and recovery objective.
- A node is ready only after replay catches the committed position.

## Failover acceptance

1. Submit a known command stream and record committed sequence.
2. Kill the leader process.
3. Verify a new leader is elected while a quorum remains.
4. Reconnect with the same client correlation IDs.
5. Confirm no duplicate execution ID and no sequence gap.
6. Replay all nodes and compare snapshot hashes.

## Dependency chaos

Use Toxiproxy scripts under `infrastructure/chaos` to inject latency or disconnect
PostgreSQL/Kafka. Matching must remain available when downstream dependencies fail.
Back office should reject new reservations when PostgreSQL is unavailable; it must
never silently approve risk or funds checks.

## Corrupt snapshot drill

Stop one follower, quarantine its latest snapshot, restart from the prior valid
snapshot plus log, and compare its state hash with the leader before returning it to
the voting set.
