# Consumer Group Coordinator

## Muc tieu
Dieu phoi thanh vien consumer group, partition assignment, va offset commit.

## State can luu
- Danh sach members va heartbeat time.
- Leader member cua group.
- Assignment generation id.
- Committed offsets theo `(topic, partition)`.

## Group protocol flow
1. Consumer `JoinGroup`.
2. Coordinator chon leader va generation.
3. Leader tinh assignment, gui `SyncGroup`.
4. Consumers heartbeat dinh ky.
5. Neu timeout/member change -> rebalance.

## API
- `JoinGroup(group_id, member_id, topics)`
- `Heartbeat(group_id, member_id, generation_id)`
- `CommitOffset(group_id, topic, partition, offset)`

## Testing
- New member join trigger rebalance.
- Member crash trigger rebalance.
- Commit offset va recover sau restart coordinator.
