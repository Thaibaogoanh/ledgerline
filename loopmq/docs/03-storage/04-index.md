# Offset Index (Optional)

## Muc tieu
Tang toc do seek offset bang sparse index thay vi scan toan segment.

## Y tuong
- Moi `N` records ghi 1 entry index.
- Entry: `(relative_offset, file_position)`.
- Khi fetch:
  1. Tim index gan nhat <= offset can tim.
  2. Seek vao file position.
  3. Scan tu do den offset dich.

## Dinh dang index file
```text
[relative_offset:int32][position:int32] repeated
```

## API
- `BuildIndexOnLoad()`
- `AppendIndex(relative_offset, file_pos)`
- `FindNearest(offset)`

## Trade-off
- Index day dac: nhanh hon nhung ton disk + RAM.
- Index thua: nhe hon nhung seek cham hon.

## Testing
- Seek offset dau, giua, cuoi segment.
- Rebuild index tu segment khi index file mat.
