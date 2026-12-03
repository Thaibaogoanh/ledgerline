# OS 03 — Mô hình I/O mạng: thread-per-connection, select/poll, epoll, io_uring, IOCP

[← OS 02](02-page-cache-and-fsync.md) · [Mục lục](../README.md) · Tiếp: [OS 04 — Process, thread, bộ nhớ ảo](04-processes-threads-memory.md)

Câu hỏi: một server phục vụ 10.000 kết nối cùng lúc thì dùng bao nhiêu thread, và thread làm gì khi kết nối chưa có dữ liệu? Đây là bài toán C10K (Dan Kegel, 1999). Trong Ledgerline:

| Thành phần | Mô hình hiện tại | Lý do |
|---|---|---|
| loopdb server (giai đoạn 2) | Thread-per-connection (như PostgreSQL dùng process-per-connection) | Số kết nối nhỏ (connection pool JDBC ~10–20), code đơn giản, giao dịch dài nhiều câu lệnh |
| loopmq broker | Thread-per-connection → sẽ chuyển sang **epoll** (giai đoạn 4) | Nhiều producer/consumer, cần chịu tải kết nối |
| Gateway Quarkus | Vert.x/Netty event loop (epoll bên dưới) | Framework lo |

## 1. Thread-per-connection

```
accept() → spawn thread → loop { read() (chặn) → xử lý → write() }
```

- **Ưu:** code tuần tự, dễ đọc, dễ debug; một kết nối chậm không ảnh hưởng kết nối khác.
- **Nhược:** mỗi thread có stack riêng. Linux mặc định 8 MiB *bộ nhớ ảo*, chỉ trang nào chạm tới mới thật sự tốn RAM; Windows mặc định 1 MiB. Mỗi lần dữ liệu tới là một lần context switch (~µs), và scheduler phải quản lý hàng nghìn thread. Ở ~10.000 kết nối, phần lớn thời gian CPU đi vào chuyển đổi và quản lý.

## 2. `select` và `poll`

```c
fd_set r; FD_SET(fd1,&r); FD_SET(fd2,&r);
select(maxfd+1, &r, NULL, NULL, timeout);  // chặn tới khi ít nhất một fd sẵn sàng
for each fd: if FD_ISSET(fd,&r) read(fd…)
```

- Mỗi lần gọi phải gửi **toàn bộ** danh sách fd vào kernel, kernel quét O(n), rồi ứng dụng lại quét O(n) để tìm fd sẵn sàng.
- `select` giới hạn `FD_SETSIZE` = 1024 trên Linux. `poll` bỏ giới hạn nhưng vẫn O(n) mỗi lần gọi.

## 3. `epoll` (Linux)

```c
int ep = epoll_create1(0);
struct epoll_event ev = { .events = EPOLLIN, .data.fd = conn };
epoll_ctl(ep, EPOLL_CTL_ADD, conn, &ev);      // đăng ký một lần
for (;;) {
    int n = epoll_wait(ep, events, 64, -1);   // chỉ trả fd đã sẵn sàng
    for (i = 0; i < n; i++) handle(events[i]);
}
```

**Bên trong kernel:**

```
epoll instance
 ├─ interest list: cây đỏ-đen các fd đã đăng ký      (thêm/xóa O(log n))
 └─ ready list: danh sách liên kết các fd đang sẵn sàng
       ▲
       │ khi gói tin tới socket, driver mạng → TCP stack → socket gọi callback
       │ (ep_poll_callback) đưa fd vào ready list và đánh thức thread đang epoll_wait
```

`epoll_wait` chỉ đọc ready list, nên chi phí tỉ lệ với **số fd sẵn sàng** chứ không phải tổng số fd. Đây là lý do epoll chịu được hàng trăm nghìn kết nối.

**Level-triggered (mặc định) và edge-triggered (`EPOLLET`):**

| | Level-triggered | Edge-triggered |
|---|---|---|
| Báo khi nào | Mỗi lần `epoll_wait` mà fd **vẫn còn** dữ liệu | Chỉ khi trạng thái **chuyển** từ không có sang có dữ liệu |
| Ứng dụng phải | Đọc bao nhiêu cũng được | Đọc tới khi `EAGAIN`, nếu không sẽ không bao giờ được báo lại |
| Lỗi thường gặp | Ghi: đăng ký `EPOLLOUT` mãi → vòng lặp quay rỗng 100% CPU | Quên đọc hết → kết nối "treo" |

Các cờ khác: `EPOLLONESHOT` (báo một lần rồi tạm tắt, tiện khi giao fd cho worker thread), `EPOLLEXCLUSIVE` (tránh *thundering herd*: nhiều thread cùng thức dậy cho một sự kiện), `EPOLLRDHUP` (bên kia đóng chiều ghi).

**Mẫu event loop chuẩn (reactor):**

```
socket nghe: non-blocking, đăng ký EPOLLIN
loop:
  events = epoll_wait()
  với mỗi event:
    socket nghe → accept4(..., SOCK_NONBLOCK) tới EAGAIN; đăng ký từng kết nối mới
    EPOLLIN     → read tới EAGAIN vào buffer của kết nối; tách các frame hoàn chỉnh; xử lý
    EPOLLOUT    → ghi phần còn trong buffer gửi; ghi hết thì bỏ EPOLLOUT
    lỗi/HUP     → đóng, giải phóng
```

**Quy tắc vàng của event loop:** không bao giờ làm việc chặn trong loop (đọc đĩa, fsync, khóa lâu, tính toán nặng). Một thao tác chặn 10 ms nghĩa là **mọi** kết nối của loop đó đứng 10 ms. Việc chặn phải chuyển sang thread pool. Broker message queue phải fsync, nên thiết kế cho loopmq ở giai đoạn 4 là: event loop lo mạng, thread ghi log lo `write` + fsync theo batch, hai bên giao tiếp qua hàng đợi.

**Backpressure:** client gửi nhanh hơn server xử lý thì buffer đọc phình to. Phải giới hạn: buffer đầy thì tạm bỏ `EPOLLIN` của kết nối đó. Kernel giữ dữ liệu trong buffer TCP; buffer đầy thì cửa sổ TCP về 0 và bên gửi tự chậm lại. Đó là backpressure lan ngược tới tận client.

## 4. `io_uring` (Linux ≥ 5.1)

Mô hình **completion** thay cho readiness:

```
user space                      kernel
 Submission Queue (SQ) ring ──► kernel lấy yêu cầu: read/write/accept/fsync…
 Completion Queue (CQ) ring ◄── kernel đặt kết quả khi xong
 (hai ring nằm trong bộ nhớ chia sẻ, mmap giữa user và kernel)
```

- Nhiều thao tác chỉ tốn **một** syscall `io_uring_enter`, thậm chí không syscall nào với `SQPOLL` (kernel có thread tự quét SQ).
- Chạy được với **file trên đĩa** (epoll thì không), kể cả fsync.
- Cái giá: API phức tạp; từng có nhiều lỗ hổng bảo mật, nên một số môi trường (Docker seccomp mặc định, Android, ChromeOS) chặn hoặc hạn chế nó.

## 5. IOCP (Windows)

Windows dùng mô hình completion từ lâu: mở socket/file với cờ overlapped, gắn vào một I/O Completion Port, gọi `WSARecv`/`ReadFile` (trả ngay), rồi các worker thread gọi `GetQueuedCompletionStatus` để nhận kết quả. Kernel cũng giới hạn số thread chạy đồng thời theo số lõi. Thư viện đa nền tảng (libuv, tokio/mio, Netty) che sự khác biệt giữa epoll, kqueue và IOCP.

## 6. Chọn mô hình nào

| Tình huống | Chọn | Ví dụ thật |
|---|---|---|
| Ít kết nối, mỗi kết nối làm việc nặng hoặc dài | Thread/process-per-connection | PostgreSQL (thêm PgBouncer khi nhiều client) |
| Rất nhiều kết nối, mỗi request nhẹ | Event loop epoll/kqueue/IOCP | Nginx, Redis (một thread chính), Netty |
| Nhiều kết nối + I/O đĩa nặng | Event loop cho mạng + thread pool cho đĩa, hoặc io_uring | Kafka (NIO + thread ghi log), ScyllaDB (Seastar) |
| Muốn code tuần tự nhưng vẫn tải cao | Green thread / async runtime | Go goroutine (netpoller trên epoll), Rust tokio, Java virtual threads |

## 7. Thực hành sẽ làm trong dự án

- **Giai đoạn 2 (loopdb server):** thread-per-connection, đã làm; luồng và lý do ở [loopdb 08](../loopdb/08-pg-wire-protocol.md). Đo bộ nhớ và độ trễ theo số kết nối đồng thời (10, 100, 1.000): giai đoạn 5.
- **Giai đoạn 4 (loopmq), đã làm:** broker chuyển sang event loop **level-triggered** (epoll trên Linux, WSAPoll trên Windows) + một thread lưu trữ làm group commit. Chọn level-triggered thay vì edge-triggered như dự định ban đầu: loop "mute" kết nối bằng `EPOLL_CTL_MOD`, và level-triggered khó sai hơn. Số đo trước/sau và lý do ở [loopmq 02](../loopmq/02-event-loop-group-commit.md); bên trong kernel ở [OS 06](06-event-loop-internals.md).
- Quan sát: `strace -c` để đếm `epoll_wait` và `read`; `perf top` để xem thời gian nằm ở kernel hay user.

## 8. Câu hỏi tự kiểm tra

1. Vì sao `epoll_wait` có chi phí O(số fd sẵn sàng) còn `poll` là O(tổng số fd)?
2. Với edge-triggered, điều gì xảy ra nếu handler chỉ đọc 4 KiB rồi quay lại `epoll_wait` trong khi socket còn 100 KiB?
3. Vì sao không được gọi fsync trong event loop, và broker nên tổ chức thread thế nào?
4. Go viết code chặn (`conn.Read`) mà vẫn phục vụ được 100.000 kết nối. Cơ chế nào bên dưới làm được điều đó?
