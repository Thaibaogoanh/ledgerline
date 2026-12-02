# Wire Protocol Design

## Muc tieu
Thiet ke protocol nho, ro rang, versioned de producer/consumer/broker giao tiep on dinh.

## API keys
- `Produce`
- `Fetch`
- `Metadata`
- `JoinGroup`
- `Heartbeat`
- `CommitOffset`

## Request header
```text
[total_len:int32][api_key:int16][api_version:int16][correlation_id:int32][client_id]
```

## Response header
```text
[total_len:int32][correlation_id:int32][error_code:int16][payload]
```

## Versioning
- Bat dau version `v1`.
- Broker support range version cho moi api.
- Neu version khong hop le -> `UnsupportedVersion`.

## Design rules
- Fixed-width primitives.
- String va bytes dung length-prefix.
- Gioi han `max_request_bytes`.

## Testing
- Compatibility test giua client version cu/moi.
- Invalid frame length phai reject som.
