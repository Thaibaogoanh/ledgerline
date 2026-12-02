# Message Format

## Muc tieu
Dinh nghia contract chung giua producer, broker, consumer de tranh mutate message.

## Schema de xuat
```cpp
struct Message {
  std::vector<uint8_t> key;
  std::vector<uint8_t> value;
  std::string topic;
  int32_t partition;
  int64_t offset;
  int64_t timestamp_ms;
  int32_t size;
  uint32_t crc32;
  std::vector<std::string> tags;
};
```

## Nguyen tac thiet ke
- `key` dung de partitioning, khong bat buoc.
- Ordering chi dam bao trong 1 partition.
- `offset` do broker gan, producer khong tu set.
- `crc32` tinh tren payload va metadata can thiet theo schema chot.

## API Reference
- `ValidateMessage(const Message&)`
- `ComputeCrc(Message&)`
- `EstimatedSize(const Message&)`

## Testing
- Tao message hop le voi key/value nho.
- Message khong co key.
- Reject neu `size` khong khop payload.

## Pitfalls
- Expose `partition` cho business layer de phat sinh coupling.
- Cho phep payload qua lon ma khong enforce `max_message_bytes`.
