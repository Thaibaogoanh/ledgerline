# Connection Pool

## Muc tieu
Tai su dung ket noi den broker de giam chi phi connect va tang throughput.

## Design
- Pool theo `broker_id`.
- Moi broker co `N` connections.
- Checkout/return connection voi timeout.

## Heuristics
- Producer throughput cao: `N` lon hon.
- Consumer thuong it connection hon producer.

## API
- `Acquire(broker_id)`
- `Release(connection)`
- `Invalidate(connection)` khi socket loi

## Pitfalls
- Pool lock contention neu dung mot mutex lon.
- Connection stale neu khong heartbeat hoac keepalive.

## Testing
- Concurrent acquire/release.
- Remove bad connections va tao moi.
