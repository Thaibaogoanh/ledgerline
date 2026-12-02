# At-Most-Once

## Dac tinh
Message co the mat, nhung khong bi deliver lap lai.

## Cau hinh de xuat
- Producer: `acks=0`, `retries=0`.
- Consumer: commit offset truoc khi process.

## Khi nao dung
- Metrics, logs telemetry, data co the chap nhan mat mot phan nho.

## Rui ro
- Mat message khi network/broker loi.
- Khong phu hop cho business transaction.
