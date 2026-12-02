# Partition Management

## Muc tieu
Partition la don vi ordering, consume assignment, va replication.

## Trach nhiem
- Giu danh sach segments cua partition.
- Append message vao active segment.
- Read message theo offset.
- Theo doi `high_watermark` va `committed_offset` (khi co replication).

## API
```cpp
class PartitionLog {
 public:
  Offset Append(Message m);
  std::vector<Message> Fetch(Offset start, size_t max_records);
  Offset HighWatermark() const;
  void ApplyRetention(TimestampMs now);
};
```

## Data flow
1. Broker nhan produce request.
2. Route den `TopicPartition`.
3. `PartitionLog::Append` ghi WAL va cap nhat offset.
4. Consumer fetch tu offset da commit cua group.

## Partition increase/decrease
- Increase: tao partition moi, message moi phan bo theo partition count moi.
- Decrease: mark partition decommission, giu lai doc den het retention.

## Testing
- Ordering test: offset tang dan va fetch dung thu tu.
- Concurrent produce/fetch test.
- Retention khong xoa segment con can cho offset hop le.
