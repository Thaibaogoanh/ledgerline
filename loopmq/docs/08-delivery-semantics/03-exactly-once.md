# Exactly-Once

## Dac tinh
Moi message duoc xu ly dung 1 lan o semantic level.

## Cach tiep can practical
- Producer idempotent (`producer_id`, `sequence_number`).
- Transaction bao gom: produce output + commit input offset.
- Downstream storage dung unique constraint/idempotency key.

## Chi phi
- Tang do phuc tap va latency.
- Tang metadata/state can quan ly.

## Khi nao can
- Payment, ledger, accounting, trading.
