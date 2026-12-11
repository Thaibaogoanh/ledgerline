# Ledgerline: design one-pager

A stock exchange whose settlement ledger runs on a **self-written database** (loopdb, Rust, zero dependencies) and whose trade events flow through a **self-written message queue** (loopmq, C++). The claim being defended is simple: **kill any process at any moment, and the double-entry ledger still balances to the last unit, with no trade lost or applied twice.**

## 1. Architecture and the end-to-end guarantee

```
 REST ─► Gateway (Quarkus) ─► Matching engine (Disruptor, single writer)
            │  OrderResult + Executions
            ▼
         FileOutbox  ── append (write, no fsync) on the request thread
            │  relay: fsync → send batch → await ALL acks → move durable cursor
            ▼
         loopmq (C++)  |  Redpanda/Kafka         ← same EventBus port, swappable
            │  Fetch (long-poll), only records below the fsync watermark
            ▼
         Settlement worker: poll → ONE DB transaction for the batch → commit offset
            │  JDBC (PostgreSQL wire protocol)
            ▼
         loopdb (Rust)  |  PostgreSQL 17           ← same SQL, same tests
```

Every hop is **at-least-once**. Exactly-once **effect** comes from one idempotency gate at the end:

| Hop | Durability rule | Failure → outcome |
|---|---|---|
| Gateway → bus | entry fsynced before it is sent; cursor moves only after every ack | crash / broker down → resend (duplicates possible, never loss) |
| Broker | ack only after group-commit fsync; consumers never see un-fsynced records | broker kill -9 → no acked record lost |
| Worker → ledger | DB commit **before** offset commit; key `exec:<executionId>` is the journal's primary key | crash between the two → batch redelivered → `DUPLICATE`, applied once |
| Worker's database account | SCRAM login; only `INSERT`/`SELECT` on journal and postings, `UPDATE` only on balances (same GRANTs on PostgreSQL) | a stolen worker password cannot rewrite or delete settled history (7 forbidden statements → `42501` on both databases; chaos test runs as this account) |
| Ledger DB | redo-only page WAL, commit record fsynced before ack | DB kill -9 mid-transaction → transaction absent, client retries whole batch |

## 2. Key decisions and trade-offs

| Decision | Alternative rejected | Why |
|---|---|---|
| loopdb: single writer + copy-on-write snapshots, page-image WAL (SQLite-style) | MVCC with row versions, ARIES undo/redo | recovery is "replay committed pages"; serializable for free; the cost (one writer) is fine for a ledger whose writes are already serialized by account |
| loopmq: one event-loop thread + storage thread with **group commit** | thread per connection, fsync per request | 16 producers: ~1.4k → ~6.5k durable records/s; p99 at 64 connections 188–223 ms → 14–25 ms |
| Ledger batch = one transaction | transaction per record | measured ~107 → ~350 settlements/s on a laptop (JDBC batching + one commit per batch, single run); one fsync per batch. Correct because the idempotency gate makes a retried batch safe |
| Outbox = log file + cursor, not a DB table | transactional outbox table + CDC | the engine has no database; a request pays one `write()` (µs), not an RTT to Kafka. Gap: a power loss can drop the last ≤ 1 relay round before fsync (kill -9 cannot) |
| Ports & adapters (`EventBus`, JDBC) | code against loopmq/loopdb directly | every test runs on the self-written stack **and** on Redpanda/PostgreSQL; the comparison is the evidence the self-written parts are correct |

## 3. Evidence

| Claim | How it is shown |
|---|---|
| loopdb survives crashes | 200 hard kills while committing: 35,334 acked transactions, 0 lost, 0 partial; recovery p50 30 ms |
| loopdb SQL is right | 4,803 randomized queries agree with SQLite; the official PostgreSQL JDBC driver passes 23/23 |
| Whole stack under chaos | 20 s, ~4,300 trades, random kill -9 of loopdb, loopmq **and** the worker (~20 kills): every trade exactly once, balances equal an in-memory model, invariants hold. Seeded, replayable |
| fsync is in the right places (loopdb) | power-loss simulation: every cut point of a 222-op trace, 1,115 disk states; 2 fsync mutations caught |
| fsync is in the right places (gateway outbox) | same idea plus failed fsyncs, non-durable file names and a second cut during recovery: 103,264 disk states; 10/10 mutations caught |
| fsync is in the right places (loopmq) | same disk model under segments and consumer offsets, with appends during a running fsync: 117,978 disk states; 21/21 mutations caught |
| Tests catch the bugs they claim to | mutation runs: "commit offset before DB" → chaos test fails (209 trades missing); 4 broker mutations, 2 outbox mutations all caught |
| Real system, not only tests | `scripts/demo-live.sh` (in CI): packaged gateway takes REST orders while Kafka is down, is killed, restarts on the same outbox; all 40 executions settle once |
| Performance is honest | same VM, same client: loopmq 2.6–3.0k vs Redpanda 1.8–2.2k durable rec/s (p99 ack 10–12 vs 22–31 ms); Redpanda wins end-to-end p50 (3.0–3.3 vs 3.6–4.3 ms). Caveats in [loopmq 02 §9](loopmq/02-event-loop-group-commit.md) |

CI: Rust on Linux/Windows, C++ with ASan/UBSan/**TSan**, Java against loopdb, PostgreSQL 17, loopmq and Redpanda, plus the live demo.

## 4. Bugs found by end-to-end runs and fuzzing (that unit tests did not)

- Exchange gateway: `compression.type=lz4` with the lz4 library excluded by the Quarkus BOM, so **every** Kafka send in prod failed, and the old fire-and-forget bridge only logged it. Found because the outbox refused to drop the results.
- Matching engine restarted its execution ids at 1, so the ledger would have discarded post-restart trades as duplicates. An idempotency key must be unique forever, not per process lifetime.
- loopmq: Fetch reopened the segment file per request: ~13 ms on Windows (most likely an antivirus scan on open). Persistent read handle → 1.2–1.8 ms end-to-end.
- loopdb fuzzing: `SELECT ((((…1))))` 100k deep overflowed a connection thread's stack and **aborted the whole server**; a negative Int16 count in a Bind message panicked the connection thread and leaked its slot. Fixed with an expression-height limit (SQLSTATE 54001, plus a test that 998 levels still plan and run on a 2 MiB stack) and protocol validation; slots are now released in `Drop`.
- `KafkaProducer.send()` blocks `max.block.ms` **per record** when the broker is down: a 100-record relay round took 100 s. Abort the batch on the first failed future.
- Gateway outbox, found by the power-loss simulation: a disk-full error in the middle of an append left half a record, and the next restart silently dropped **every later entry, fsynced or not**. Also: the new log's directory entry was never fsynced, page-cache-only records were treated as durable after a restart, and a retried fsync could report a false success. The outbox now rewrites its pending entries to a new file instead of trusting a suspect one.
- loopmq, same method: a failed fsync while rolling a segment was ignored, so the next fsync (of the new file) ACKed records that were not on disk; records found only in the page cache after a restart were served to consumers as durable; retention could delete a segment from the middle of the log when a producer's clock was wrong.

## 5. Known limits (stated, not hidden)

- kill -9 is not power loss: the OS page cache survives a process kill. loopdb has a **power-loss simulation**: every write/truncate/fsync of a workload is recorded, then 1,115 post-cut disk states (un-fsynced writes lost, kept or torn at 512 B) are recovered and checked; removing the commit fsync or the checkpoint fsync turns it red, which kill-based tests cannot do. The gateway outbox and loopmq have their own. Not yet done: a physical power cut (VM reset / LazyFS).
- The matching engine keeps state in memory (no durable command journal); the outbox protects results, not the order book.
- loopdb: one writer at a time (commits share fsyncs, so concurrent clients scale: ~3.8x at 16 threads, nothing at 1), SCRAM-SHA-256 logins and PostgreSQL-style table privileges (owner, GRANT/REVOKE, no roles) and TLS through a small Go sidecar, loopdb-tls (the PostgreSQL SSLRequest negotiation is ours, the cryptography is Go's crypto/tls; no SCRAM channel binding since TLS ends at the sidecar). Without an account file loopdb only listens on loopback, and loopdb-tls refuses to front it; fuzzing is mutation-based without coverage guidance; a panic that leaves shared state half-changed stops the whole server (PostgreSQL-style crash restart, but relying on a supervisor to restart the process).
- Single node everywhere: no replication or consensus. Durability is "fsync on one disk".

## 6. Where to read next

[README](../README.md) · [ROADMAP and test list](../ROADMAP.md) · [loopdb WAL & recovery](loopdb/03-wal-and-recovery.md) · [loopmq event loop & group commit](loopmq/02-event-loop-group-commit.md) · [ledger delivery semantics](ledger/02-delivery-semantics.md) · [chaos test](ledger/03-chaos-testing.md) · [outbox](exchange/01-outbox.md)
