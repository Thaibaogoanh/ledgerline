# Message Batching

## Muc tieu
Tang throughput bang cach gom nhieu message thanh it request/it disk writes hon.

## Batch policy
- Flush khi dat `batch_size`.
- Hoac qua `linger_ms`.
- Hoac khi producer goi `flush()`.

## Data structure
```cpp
class MessageBatch {
  std::vector<Message> messages;
  size_t current_bytes;
  size_t max_bytes;
  std::chrono::steady_clock::time_point first_append_ts;
};
```

## Flow
1. Producer append message vao batch theo `(topic, partition)`.
2. Background sender scan batch ready.
3. Gui 1 produce request chua nhieu records.
4. Nhan ack va resolve futures.

## Trade-off
- Batch lon -> throughput cao hon, latency cao hon.
- Batch nho -> latency thap hon, throughput giam.

## Testing
- Flush by size.
- Flush by linger timeout.
- Thread-safety khi nhieu thread cung send.

## Pitfalls
- Queue batch vo han khi broker cham.
- Lock qua dai quanh network send.
