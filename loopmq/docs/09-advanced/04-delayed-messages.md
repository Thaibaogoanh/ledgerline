# Delayed and Scheduled Messages

## Muc tieu
Ho tro gui message ngay bay gio nhung deliver vao tuong lai.

## Thiet ke
- Producer dat `deliver_at_ms` hoac `delay_ms`.
- Broker dua message vao delay storage (special topic).
- Scheduler thread quet va chuyen message den topic dich khi den han.

## Lua chon scheduler
- Delay levels co dinh (de, nhanh).
- Hierarchical timing wheel (linh hoat hon).

## Testing
- Delay ngan/dai.
- Broker restart giua qua trinh delay.
- Dam bao message khong deliver som hon deadline.
