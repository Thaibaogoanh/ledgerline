# Consumer Group Model

## Muc tieu
Scale consume theo ngang, moi partition chi duoc 1 consumer trong cung group doc tai mot thoi diem.

## Rule co ban
- Nhieu groups co the cung doc 1 topic.
- Trong 1 group: 1 partition -> toi da 1 active consumer.
- Neu consumers > partitions, phan du se idle.

## Assignment strategies
- Range assignor.
- Round-robin assignor.
- Sticky assignor (giam movement khi rebalance).

## Group state machine (rut gon)
- `Empty` -> `PreparingRebalance` -> `CompletingRebalance` -> `Stable`.

## Testing
- Add consumer moi.
- Remove consumer cu.
- Scale partitions va observe assignment moi.
