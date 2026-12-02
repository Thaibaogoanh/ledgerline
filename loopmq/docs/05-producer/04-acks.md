# Acknowledgment Handling

## Muc tieu
Cho phep chon trade-off giua latency va durability.

## Modes
- `acks=0`: gui fire-and-forget, latency thap nhat, co the mat data.
- `acks=1`: leader ghi xong moi ack, co rui ro mat neu leader crash som.
- `acks=all`: doi toan bo ISR, an toan nhat, latency cao hon.

## Retry
- `acks=0`: thuong khong retry.
- `acks=1/all`: retry cho timeout/not-leader/network transient.
- Co `delivery_timeout_ms` de tranh retry vo han.

## API/Config lien quan
- `retries`
- `retry_backoff_ms`
- `request_timeout_ms`
- `delivery_timeout_ms`

## Testing
- Simulate leader fail sau ack=1.
- ack=all voi 1 follower cham.
- Verify retry co backoff.
