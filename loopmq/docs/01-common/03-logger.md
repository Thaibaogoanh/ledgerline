# Logging Framework

## Muc tieu
Log du de debug production issue ma khong gay overhead qua lon.

## Logging levels
- `TRACE`: chi dung khi debug sau.
- `DEBUG`: luong xu ly noi bo.
- `INFO`: lifecycle su kien quan trong.
- `WARN`: retry, slow path, failover.
- `ERROR`: request that bai, data corrupt.

## Khuyen nghi implementation
- Dung `spdlog` hoac wrapper tuong tu.
- Asynchronous logger cho path nong (produce/fetch).
- Log theo key-value de de parse:
  - `topic`, `partition`, `offset`, `broker_id`, `group_id`, `correlation_id`.

## Rule log
- Moi request co `correlation_id`.
- Loi user-facing map ve `ErrorCode` ro rang.
- Khong log payload message day du (bao mat + dung luong).

## Testing
- Verify format line log.
- Verify level filter.
- Benchmark logger overhead trong hot loop.

## Pitfalls
- Log trong lock scope de gay latency spikes.
- Log flood khi retry loop khong co rate-limit.
