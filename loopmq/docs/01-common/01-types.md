# Common Types and Conventions

## Muc tieu
Thong nhat kieu du lieu, naming convention, va semantic cho toan bo codebase.

## Kieu du lieu cot loi
- `TopicName`: `std::string`
- `PartitionId`: `int32_t`
- `Offset`: `int64_t`
- `TimestampMs`: `int64_t`
- `BrokerId`: `int32_t`
- `ConsumerGroupId`: `std::string`

## Delivery enums
```cpp
enum class AckLevel { None = 0, Leader = 1, All = -1 };
enum class DeliverySemantics { AtMostOnce, AtLeastOnce, ExactlyOnce };
enum class ErrorCode { Ok, Timeout, NotLeader, TopicNotFound, CorruptData };
```

## Nguyen tac
- Dung fixed-width integer (`int32_t`, `int64_t`) cho protocol va storage.
- Offset la monotonic increase trong tung partition.
- Khong expose internals cua broker vao API public neu khong can thiet.

## API Reference de tao file `include/common/types.hpp`
- Type alias cho IDs va offsets.
- Enum cho ack level, error code, delivery semantics.
- Struct nho cho metadata (`TopicPartition`, `RecordMetadata`).

## Testing
- Compile-time check size cua kieu protocol-critical.
- Test hash/equality cho `TopicPartition` neu dung lam key map.

## Pitfalls
- Dung `size_t` trong protocol de serialize se khac nhau theo platform.
- Tron signed/unsigned khi tinh offset de gay overflow bug.
