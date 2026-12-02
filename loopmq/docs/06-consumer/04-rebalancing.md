# Rebalancing Protocol

## Muc tieu
Tai phan bo partitions khi membership thay doi ma han che downtime consume.

## Trigger rebalance
- Consumer join/leave group.
- Consumer heartbeat timeout.
- Topic partition count thay doi.

## Flow co ban
1. Coordinator tang `generation_id`.
2. Members join lai.
3. Chon leader member.
4. Leader tinh assignment.
5. Sync assignment cho all members.
6. Members tiep tuc consume voi generation moi.

## Co-op rebalance (nang cao)
- Thu hoi partition theo giai doan thay vi revoke tat ca.
- Giam stop-the-world consume.

## Testing
- Crash member giua rebalance.
- Stale generation commit phai bi reject.
- Heartbeat timeout dung threshold.
