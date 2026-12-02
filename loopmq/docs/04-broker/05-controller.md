# Cluster Controller

## Muc tieu
Mot broker dong vai tro controller de quan ly metadata cluster va assignment.

## Trach nhiem
- Broker membership (alive/dead detection).
- Leader election cho moi partition.
- Replica reassignment khi add/remove broker.
- Persist metadata versioned.

## Coordination service
- Dung ZooKeeper/etcd de:
  - Elect controller.
  - Store ephemeral broker liveness.
  - Store cluster metadata snapshots.

## Failure handling
- Controller crash -> election moi.
- New controller load metadata va tiep tuc assignment.

## Testing
- Controller failover.
- Broker crash -> leader move.
- Add broker -> replica migration co controlled rollout.
