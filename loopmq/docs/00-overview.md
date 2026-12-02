# Distributed Message Queue in C++

## Muc tieu
Xay dung mot distributed message queue theo model pub/sub, co kha nang mo rong ngang, luu tru ben vung tren dia, va ho tro nhieu delivery semantics.

## Functional Scope
- Producer gui message vao topic.
- Consumer group consume message theo partition assignment.
- Ho tro consume lai message bang offset.
- Ho tro retention de xoa du lieu cu theo thoi gian.
- Ho tro ordering trong tung partition.

## Non-Functional Scope
- Throughput cao voi batching va sequential disk I/O.
- Latency thap cho use case queue truyen thong.
- High availability bang replication + ISR.
- Fault tolerance khi broker/consumer crash.

## Kien truc tong quan
```mermaid
flowchart LR
    producer[Producer Clients] --> brokerCluster[Broker Cluster]
    consumer[Consumer Groups] --> brokerCluster
    brokerCluster --> wal[WAL Segments]
    brokerCluster --> stateStore[Offset/Group State]
    brokerCluster --> metaStore[Topic Metadata]
    brokerCluster <--> coord[Coordination Service]
```

## Modules chinh
- `common`: kieu du lieu, config, error, logger, CRC.
- `message`: schema message, serialization, batch.
- `storage`: WAL segment, partition, retention.
- `broker`: topic manager, coordinator, replication.
- `producer`: partitioning, buffering, retry, ack.
- `consumer`: poll loop, offset commit, rebalance.
- `network`: wire protocol, TCP server/client.

## Trinh tu implement khuyen nghi
1. Foundation (`common`, `message`).
2. Storage (`segment`, `partition`, `retention`).
3. Network protocol + broker handlers.
4. Producer va consumer SDK.
5. Replication, ISR, delivery semantics.

## Dinh huong test
- Unit test cho serialization, segment append/read, CRC.
- Integration test producer -> broker -> consumer.
- Failure test: broker down, consumer rebalance, retry path.
