# Broker-Side Message Filtering

## Muc tieu
Giam network traffic bang cach chi tra message can thiet cho consumer.

## Design
- Producer gan `tags` vao metadata message.
- Consumer subscribe kem filter expression don gian (vd: tag IN {checkout,refund}).
- Broker loc dua tren metadata, khong parse payload.

## Luu y
- Filter qua phuc tap se lam broker nang.
- Tranh de lo payload nhay cam trong logic filter.

## Testing
- Filter dung/sai tag.
- Benchmark overhead khi filter bat.
