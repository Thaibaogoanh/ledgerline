# Topic Manager

## Muc tieu
Quan ly metadata topic local va mapping den partitions.

## Chuc nang
- Create topic moi (so partition, replication factor).
- Load topic tu metadata store khi startup.
- Route request den partition object.
- Ho tro partition expansion.

## API
```cpp
class TopicManager {
 public:
  ErrorCode CreateTopic(const TopicConfig& cfg);
  PartitionLog* GetPartition(const std::string& topic, int32_t partition);
  std::vector<int32_t> ListPartitions(const std::string& topic);
};
```

## Implementation details
- Dung `unordered_map<TopicName, TopicState>`.
- Moi `TopicState` co vector partitions + rw lock.
- Persist metadata thay doi qua controller path.

## Testing
- Create/get/list topic.
- Concurrent produce voi topic moi tao.
- Invalid partition tra `PartitionNotFound`.
