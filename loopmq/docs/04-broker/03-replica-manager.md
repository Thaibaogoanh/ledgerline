# Replica Manager and ISR

## Muc tieu
Dam bao availability va durability bang replication theo partition.

## Concepts
- Leader replica: nhan produce va phuc vu fetch mac dinh.
- Follower replicas: pull data tu leader.
- ISR: tap replica duoc xem la bat kip leader trong nguong lag.

## Commit rule
- `ack=all`: commit khi toan bo ISR da ghi.
- `ack=1`: commit khi leader ghi xong.
- `ack=0`: producer khong doi ack.

## API
```cpp
class ReplicaManager {
 public:
  bool IsLeader(TopicPartition tp) const;
  std::vector<BrokerId> InSyncReplicas(TopicPartition tp) const;
  void UpdateFollowerLag(TopicPartition tp, BrokerId follower, int64_t lag);
  void RecomputeIsr(TopicPartition tp);
};
```

## Testing
- Follower cham bi loai ISR.
- Follower bat kip duoc them lai ISR.
- Leader failover va du lieu commit khong mat.
