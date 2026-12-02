# Offset Management

## Muc tieu
Quan ly tien do consume de dam bao replay/khong mat message theo semantics.

## Khai niem
- `position`: offset tiep theo consumer se doc.
- `committed_offset`: offset da xac nhan cho group.

## Commit strategies
- Auto-commit: de dung, nhung kho kiem soat duplication.
- Manual commit: commit sau khi process thanh cong (khuyen nghi).

## Delivery semantic lien quan
- At-most-once: commit truoc process.
- At-least-once: process truoc, commit sau.
- Exactly-once: can transaction/idempotency phia downstream.

## API
- `CommitSync(tp, offset)`
- `CommitAsync(tp, offset, callback)`
- `FetchCommitted(tp)`

## Testing
- Crash giua process va commit.
- Commit offset out-of-order bi reject.
