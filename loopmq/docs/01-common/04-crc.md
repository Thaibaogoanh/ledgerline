# CRC32 and Data Integrity

## Muc tieu
Phat hien message bi hong khi ghi doc dia hoac truyen qua mang.

## Kien thuc nen
- CRC32 la checksum nhanh, khong phai crypto hash.
- Muc dich: detect random corruption, khong dung cho security.

## Thiet ke schema
Moi message luu:
- `size`
- `payload bytes`
- `crc32(payload)`

Khi read:
1. Doc payload.
2. Tinh lai CRC32.
3. So sanh voi CRC da luu.
4. Neu khac => `ErrorCode::CorruptData`.

## Implementation guide (`include/common/crc.hpp`)
```cpp
uint32_t Crc32(const uint8_t* data, size_t len);
uint32_t Crc32(std::span<const uint8_t> bytes);
```

## Performance notes
- Dung lookup table 256 phan tu.
- Tranh cap phat bo nho khi tinh CRC.
- Co the them SIMD sau neu can.

## Testing
- Golden vectors (chuoi co checksum da biet).
- Empty buffer.
- Buffer lon (>= 1MB).

## Pitfalls
- Tinh CRC tren bytes da nen roi lai decode sai order.
- Khong gom header fields vao checksum theo schema thong nhat.
