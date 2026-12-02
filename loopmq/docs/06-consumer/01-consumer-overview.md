# Consumer Architecture

## Muc tieu
Consume message theo group, commit offset an toan, va ho tro replay.

## Thanh phan
- `SubscriptionState`: topics dang subscribe.
- `Fetcher`: pull records tu broker.
- `OffsetManager`: quan ly position va committed offset.
- `HeartbeatThread`: giu membership trong group.

## Poll flow
1. `subscribe(topics)`.
2. Join group + sync assignment.
3. `poll(timeout)` fetch records theo assigned partitions.
4. Process records.
5. Commit offset theo mode.

## API
```cpp
void Subscribe(std::vector<std::string> topics);
std::vector<ConsumerRecord> Poll(std::chrono::milliseconds timeout);
void CommitSync();
void CommitAsync();
void Seek(TopicPartition tp, int64_t offset);
```

## Testing
- Poll khi khong co data (long poll).
- Restart consumer tiep tuc tu offset commit.
- Parallel consumers trong cung group.
