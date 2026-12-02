# Broker Architecture

## Muc tieu
Broker la trung tam xu ly produce/fetch, quan ly partition local, va dieu phoi coordination.

## Thanh phan chinh
- `RequestHandlers`: xu ly API protocol.
- `TopicManager`: lookup topic/partition local.
- `PartitionLog`: append/fetch WAL.
- `ReplicaManager`: leader/follower + ISR.
- `GroupCoordinator`: quan ly consumer group state.

## Runtime loops
- Network I/O loop.
- Replication fetch loop (follower -> leader).
- Retention cleanup loop.
- Group heartbeat timeout loop.

## API handlers can co
- `HandleProduce`
- `HandleFetch`
- `HandleMetadata`
- `HandleJoinGroup`/`HandleHeartbeat`/`HandleCommitOffset`

## Testing
- Broker start/stop.
- Produce/fetch end-to-end.
- Crash recovery tu data dir ton tai.
