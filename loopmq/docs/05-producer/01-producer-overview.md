# Producer Architecture

## Muc tieu
Gui message hieu qua den dung leader partition, co batching, retry, va ACK policy.

## Thanh phan
- `MetadataCache`: topic -> partition leaders.
- `Partitioner`: chon partition tu key.
- `BatchAccumulator`: gom message theo partition.
- `Sender`: gui batch den broker va xu ly ack.

## Send flow
1. Validate record.
2. Lay metadata topic.
3. Chon partition.
4. Append vao batch.
5. Sender thread flush khi ready.
6. Retry neu loi retryable.

## API
```cpp
std::future<RecordMetadata> Send(const ProducerRecord& rec);
void Flush();
void Close();
```

## Testing
- Send async + future complete.
- Retry khi `NotLeader`.
- Flush dam bao khong con batch pending.
