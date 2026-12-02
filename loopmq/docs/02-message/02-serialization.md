# Binary Serialization

## Muc tieu
Encode/decode request, response va message theo format on-wire on-disk on dinh.

## Lua chon
- Ban dau: manual binary encoding (de kiem soat byte layout).
- Sau co the chuyen sang Protobuf neu can compatibility tooling.

## Frame de xuat
```text
[total_len][api_key][version][correlation_id][payload...]
```

Message payload:
```text
[topic_len][topic][partition][offset][timestamp][key_len][key][value_len][value][crc]
```

## Implementation guide
1. Tao `ByteWriter`/`ByteReader` cho little-endian (hoac network byte order, chot 1 kieu).
2. Check boundary moi lan read (`remaining() >= needed`).
3. Version protocol trong header de future-proof.
4. Tra ve `ErrorCode::InvalidRequest` neu decode fail.

## API
- `std::vector<uint8_t> Serialize(const Message&)`
- `Result<Message, ErrorCode> DeserializeMessage(std::span<const uint8_t>)`

## Testing
- Roundtrip encode/decode.
- Fuzz input bytes random.
- Compatibility test theo protocol version.

## Pitfalls
- Dung `reinterpret_cast` truc tiep struct -> bytes (padding/endianness loi).
- Khong gioi han kich thuoc field string/value.
