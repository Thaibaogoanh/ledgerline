# Configuration System

## Muc tieu
Tach cau hinh khoi code, cho phep tune throughput/latency/retention theo moi truong.

## Nhom config
- Broker config: `broker_id`, `listen_addr`, `data_dir`, `segment_bytes`, `retention_hours`.
- Producer config: `acks`, `retries`, `batch_size`, `linger_ms`, `request_timeout_ms`.
- Consumer config: `group_id`, `fetch_min_bytes`, `fetch_max_wait_ms`, `auto_commit`.

## Thiet ke
- File config dang `YAML` hoac `JSON`.
- Parse 1 lan luc startup, validate, dong bang config object (immutable config).
- Gia tri default hop ly cho local dev.

## Implementation guide
1. Tao struct config trong `include/common/config.hpp`.
2. Tao parser trong `src/common/config_loader.cpp`.
3. Validate range:
   - `segment_bytes > 1MB`
   - `retention_hours >= 1`
   - `batch_size <= request_max_bytes`
4. In ra effective config khi startup.

## Testing
- Parse file day du.
- Parse file thieu field (fallback default).
- Parse invalid type/range tra ve loi ro rang.

## Pitfalls
- Cho phep default "im lang" qua nhieu se kho debug.
- Runtime mutable config ma khong dong bo thread-seftety.
