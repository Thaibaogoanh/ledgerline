# Retention and Truncation

## Muc tieu
Quan ly vong doi du lieu de can bang giua chi phi luu tru va replay nhu cau.

## Chinh sach
- Time-based retention: xoa segments co `max_timestamp < now - retention`.
- Size-based retention: xoa tu segment cu nhat den khi du size.

## Rule an toan
- Khong xoa active segment.
- Khong xoa segment chua vuot qua low watermark replication policy (neu bat buoc).
- Decommissioned partition chi xoa sau het retention.

## Implementation steps
1. Background cleanup thread moi `retention_check_interval`.
2. Liet ke inactive segments theo thu tu cu -> moi.
3. Danh dau xoa (optional grace period), sau do delete file.
4. Ghi audit log moi lan truncate.

## Observability
- Metric: `retention_deleted_segments_total`
- Metric: `retention_bytes_freed_total`
- Metric: `partition_oldest_segment_age_seconds`

## Testing
- Time travel test (mock clock).
- Ensure consumer fetch offset cu tra ve loi ro rang (`OffsetOutOfRange`).
