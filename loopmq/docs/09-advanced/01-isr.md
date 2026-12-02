# In-Sync Replicas (ISR)

## Muc tieu
Can bang giua do ben du lieu va throughput.

## Dinh nghia
Replica duoc xem in-sync neu lag nho hon nguong cau hinh.

## Tham so quan trong
- `replica_lag_max_messages` hoac `replica_lag_max_ms`.
- `min_insync_replicas`.

## Hanh vi
- Replica cham bi loai ISR.
- Catch-up xong duoc them lai.
- `acks=all` phu thuoc vao ISR hien tai.
