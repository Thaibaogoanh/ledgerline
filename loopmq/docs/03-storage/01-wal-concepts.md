# WAL Concepts

## Muc tieu
Dung append-only log tren dia de dat throughput cao va retention lon.

## Vi sao WAL
- Access pattern tu nhien cua MQ la sequential append + sequential scan.
- Sequential I/O tren disk nhanh hon random I/O.
- Don gian hoa data model (khong update in-place).

## Nguyen ly
- Moi partition co log rieng.
- Moi record co offset tang dan.
- Active segment nhan ghi moi; inactive segment chi doc.

## Retention
- Time-based: xoa segment cu hon `retention_hours`.
- Size-based: giu tong dung luong <= `retention_bytes`.

## Implementation note
- Dung `fsync` theo chinh sach: moi request, theo interval, hoac batched.
- Luc crash, broker replay tu segment gan nhat de phuc hoi `next_offset`.

## Testing
- Append 1M records va đo throughput.
- Crash-recovery test voi segment dang mo.
- Verify offset lien tuc sau restart.
