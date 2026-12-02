# Leader Election

## Muc tieu
Chon 1 leader cho moi partition va 1 controller cho cluster.

## Cach lam
- Coordination service luu ephemeral node cua broker song.
- Controller duoc elect tu broker dang song.
- Khi leader partition down, controller chon follower trong ISR len lam leader.

## Rule
- Uu tien replica trong ISR.
- Tranh split-brain bang generation/epoch.

## Testing
- Broker leader crash.
- Controller crash.
- Rapid flap network.
