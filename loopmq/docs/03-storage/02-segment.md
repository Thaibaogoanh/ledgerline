# Segment Implementation

## Muc tieu
Quan ly file log co kich thuoc gioi han de de truncate va recover.

## Quy uoc file
- Ten file: `00000000000000000000.log` (base offset).
- Cung cap metadata:
  - `base_offset`
  - `next_offset`
  - `bytes_written`
  - `is_active`

## Record layout
```text
[record_len][record_bytes][record_crc]
```

## API de xuat
```cpp
class Segment {
 public:
  Offset Append(const Message& m);
  Result<std::vector<Message>, ErrorCode> ReadFrom(Offset start, size_t max_records);
  bool Contains(Offset off) const;
  void Flush();
  void Close();
};
```

## Implementation steps
1. Open file in append+binary mode.
2. On append: serialize -> write len + payload + crc.
3. Track index in memory `offset -> file_pos` (co the sparse).
4. Rotate segment khi qua `segment_max_bytes`.

## Testing
- Read lai dung data sau nhieu lan rotate.
- Corrupted tail record phai detect va bo qua safely.

## Pitfalls
- Goi `flush` qua thuong xuyen lam giam throughput.
- Khong lock append path trong moi segment.
