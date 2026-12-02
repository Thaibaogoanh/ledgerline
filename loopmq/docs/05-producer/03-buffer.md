# Producer Buffer and Accumulator

## Muc tieu
Giam so request nho bang bo dem message trong RAM.

## Cac cau hinh chinh
- `buffer_memory_bytes`
- `batch_size_bytes`
- `linger_ms`
- `max_in_flight_requests`

## Co che
- Moi `(topic,partition)` co 1 deque batches.
- Batch dang mo nhan message moi.
- Sender lay batch ready de gui.
- Neu het bo nho buffer: block hoac fail nhanh (configurable).

## Threading
- Application threads: append message.
- Sender thread: flush network.
- Can lock nho theo partition de tranh contention.

## Testing
- Buffer full behavior.
- Multi-thread produce race.
- Batch rotate dung threshold.
