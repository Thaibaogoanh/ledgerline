# OS 04 — Process, thread, bộ nhớ ảo và kill

[← OS 03](03-epoll-and-io-models.md) · [Mục lục](../README.md)

## 1. Process và thread

| | Process | Thread |
|---|---|---|
| Không gian địa chỉ | Riêng | Chung với các thread khác trong process |
| fd/handle | Bảng riêng (fork thì sao chép) | Chung |
| Chi phí tạo | Cao hơn (bảng trang, copy-on-write khi `fork`) | Thấp hơn |
| Một bên crash | Process khác không sao | Cả process chết |

PostgreSQL chọn **process-per-connection**: một backend lỗi bộ nhớ không làm sập các kết nối khác, đổi lại tốn RAM và phải dùng shared memory cho buffer pool. MySQL và loopdb chọn **thread-per-connection**: rẻ hơn, chia sẻ cache trực tiếp, nhưng một thread làm hỏng bộ nhớ là sập cả server. Rust giảm mạnh rủi ro này nhờ kiểm tra bộ nhớ lúc biên dịch.

## 2. Bộ nhớ ảo trong một database

Mỗi process thấy một không gian địa chỉ ảo riêng. Bảng trang của CPU (và TLB) dịch địa chỉ ảo sang khung trang vật lý.

- Trang chỉ được cấp RAM thật khi chạm lần đầu (*page fault*). `Vec::with_capacity(1 GB)` chưa tốn 1 GB RAM.
- **RSS** (resident set size) là phần đang thật sự nằm trong RAM. Với loopdb, RSS ≈ cache trang (`cache_pages × 8 KiB`) + trang bẩn của giao dịch ghi + phần còn lại.
- Page cache của OS **không** tính vào RSS của tiến trình. Vì vậy một database "chỉ dùng 200 MB RSS" vẫn có thể đang hưởng lợi từ vài GB cache của OS.
- Trong container, giới hạn bộ nhớ của cgroup **tính cả page cache** do container đó gây ra. Kernel sẽ thu hồi page cache trước khi OOM-kill, nhưng chỉ số "memory usage" trên dashboard trông rất cao. Phải nhìn `memory.stat` (anon và file) để phân biệt.

## 3. Copy-on-write ở hai tầng

- **Tầng OS:** `fork()` không sao chép bộ nhớ ngay. Hai process dùng chung trang, đánh dấu chỉ đọc; bên nào ghi thì kernel mới sao chép trang đó. Redis dùng điều này để chụp snapshot RDB.
- **Tầng loopdb:** `WriteTxn.page_mut` sao chép trang 8 KiB khi sửa lần đầu. Cùng một ý tưởng: chia sẻ cho tới khi có người sửa. Nhờ đó reader không bao giờ thấy trang đang sửa.

## 4. Kill: điều gì còn, điều gì mất

| Tín hiệu / sự kiện | Destructor/`Drop` chạy? | Buffer trong process (vd. `BufWriter`) | Page cache của OS | Dữ liệu đã fsync |
|---|---|---|---|---|
| Thoát bình thường | Có | Được flush | Còn | Còn |
| `SIGTERM` (có handler) | Nếu chương trình tự xử lý | Tùy chương trình | Còn | Còn |
| `SIGKILL` / `TerminateProcess` / panic=abort | **Không** | **Mất** | Còn | Còn |
| Kernel panic / mất điện | — | Mất | **Mất** (phần chưa writeback) | Còn |

- Crash harness của loopdb dùng hàng thứ ba (kill cứng): chứng minh logic khôi phục đúng và không dựa vào `Drop`.
- Hàng thứ tư là lý do cần fsync, và cần thử nghiệm bằng VM (xem [loopdb 03 §6](../loopdb/03-wal-and-recovery.md#6-kiểm-chứng)).
- Kubernetes gửi `SIGTERM`, chờ `terminationGracePeriodSeconds` (mặc định 30 giây), rồi `SIGKILL`. Server tốt phải dừng nhận việc mới, làm nốt việc dở và đóng sạch trong khoảng đó (graceful shutdown).

## 5. Câu hỏi tự kiểm tra

1. Vì sao một process dùng 200 MB RSS vẫn có thể làm container chạm giới hạn bộ nhớ 1 GB?
2. Dữ liệu nằm trong `BufWriter` của Rust còn hay mất khi process bị `SIGKILL`? Còn khi gọi `std::process::exit`?
3. So sánh rủi ro của process-per-connection và thread-per-connection khi có lỗi bộ nhớ.
