# Error Handling Patterns

## Muc tieu
Thong nhat cach bao loi giua storage, broker, network, producer, consumer.

## Mo hinh de xuat
- Internal layer: tra ve `Result<T, ErrorCode>` hoac `std::expected`.
- API boundary: map sang response protocol (`error_code`, `error_message`).
- Chi throw exception cho startup fatal, khong throw trong hot path.

## Error taxonomy
- Retryable: timeout, not leader, network transient.
- Non-retryable: topic not found, invalid request, corrupt payload.
- Fatal: disk full, metadata unavailable keo dai.

## Retry policy
- Exponential backoff + jitter.
- Co `max_retries`.
- Respect idempotency key neu can exactly-once.

## Implementation guide
1. Dinh nghia `ErrorCode` enum tai `types.hpp`.
2. Tao helper `IsRetryable(ErrorCode)`.
3. Tao mapping tu `ErrorCode` sang chuoi debug.
4. Standard hoa log format cho error context.

## Testing
- Unit test cho `IsRetryable`.
- Integration test producer retry khi `NotLeader`.
- Verify consumer khong commit offset neu process fail.

## Pitfalls
- Nuot loi (swallow error) lam mat signal.
- Tra ve generic error qua som lam kho debug root cause.
