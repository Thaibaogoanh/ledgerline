# Partitioner Strategies

## Muc tieu
Quyet dinh partition de can bang tai va dam bao ordering theo key.

## Chien luoc mac dinh
- Co `key`: `hash(key) % partition_count`.
- Khong `key`: round-robin hoac sticky partitioning.

## Sticky partitioning
- Giu 1 partition tam thoi de dong goi batch lon hon.
- Doi partition khi batch flush.

## API
```cpp
class Partitioner {
 public:
  virtual int32_t Select(const ProducerRecord& rec, int32_t partition_count) = 0;
};
```

## Testing
- Cung key -> cung partition.
- Khong key -> phan bo tuong doi deu.
- Partition count thay doi -> behavior du doan duoc.
