# At-Least-Once

## Dac tinh
Khong mat message, nhung co the bi deliver trung lap.

## Cau hinh de xuat
- Producer: `acks=1` hoac `acks=all`, co retry.
- Consumer: process thanh cong roi moi commit offset.

## Yeu cau downstream
- Nen idempotent, hoac co co che dedup bang message key/event id.

## Use cases
- Event sourcing, order pipeline, audit trails.
