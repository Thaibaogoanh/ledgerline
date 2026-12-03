# OS 06: Bên trong một event loop: epoll trong kernel, đánh thức chéo thread, timer, SIGPIPE, sanitizer

[Mục lục tài liệu](../README.md) · [OS 03: epoll, io_uring, IOCP](03-epoll-and-io-models.md) · [OS 05: socket teardown](05-atomic-replace-and-socket-teardown.md) · [loopmq 02](../loopmq/02-event-loop-group-commit.md)

[OS 03](03-epoll-and-io-models.md) giới thiệu các mô hình I/O. Bài này đi xuống những gì xảy ra khi broker loopmq (giai đoạn 4) thực sự chạy một event loop: kernel làm gì trong `epoll_wait`, một thread khác đánh thức loop ra sao, timer nằm ở đâu, và vì sao vài chi tiết nhỏ (SIGPIPE, số fd, ASLR) có thể làm sập cả process.

## 1. Đường đi của một byte tới `epoll_wait`

```
card mạng / loopback
  └─► softirq NET_RX: TCP xử lý segment, chép dữ liệu vào receive queue của socket
        └─► sk_data_ready(sk) → đánh thức mọi thứ đang chờ trên wait queue của socket
              ├─ thread đang block trong recv()          (mô hình thread-per-connection)
              └─ ep_poll_callback(epitem)                  (đã epoll_ctl ADD)
                    ├─ đưa epitem vào rdllist (ready list) của eventpoll
                    └─ đánh thức thread đang ngủ trong epoll_wait (wait queue của eventpoll)
epoll_wait(): lấy rdllist, với mỗi epitem gọi lại f_op->poll() để lấy trạng thái HIỆN TẠI,
              chép ra mảng epoll_event của user.
              Level-triggered: epitem còn sẵn sàng thì được đưa LẠI vào rdllist,
              nên lần epoll_wait sau vẫn thấy nó.
              Edge-triggered: không đưa lại, chỉ có callback mới đưa vào.
```

Ba cấu trúc chính trong `fs/eventpoll.c`:

| Cấu trúc | Là gì |
|---|---|
| `struct eventpoll` | Đối tượng sau fd trả về bởi `epoll_create1`: cây đỏ-đen `rbr` chứa mọi epitem, danh sách `rdllist`, wait queue của các thread đang `epoll_wait` |
| `struct epitem` | Một cặp (file, fd) đã đăng ký: mặt nạ sự kiện, `data` của user, nút trong cây, nút trong rdllist |
| `eppoll_entry` | "Móc" epitem vào wait queue của socket, để socket gọi `ep_poll_callback` khi có dữ liệu |

Hệ quả thực tế:

- **Chi phí `epoll_wait` tỉ lệ với số fd sẵn sàng**, không phải số fd được theo dõi. `poll`/`WSAPoll` thì truyền cả mảng mỗi lần gọi và kernel duyệt hết (O(n)).
- `epoll_ctl(MOD)` để bật/tắt `EPOLLOUT` hay "mute" `EPOLLIN` là một syscall cho mỗi lần đổi. loopmq chỉ gọi khi mặt nạ thật sự đổi (`UpdateInterest` so với `c.interest`).

## 2. epoll theo dõi *open file description*, không phải số fd

`epitem` được khóa bằng (`struct file *`, số fd). Hệ quả kinh điển:

```c
int a = accept(...);           // fd 7 → file description F
epoll_ctl(ep, ADD, a, ...);
int b = dup(a);                // fd 8 → CÙNG F
close(a);                      // F chưa bị giải phóng (b còn giữ)
                               // → epitem (F, 7) VẪN nằm trong epoll và vẫn báo sự kiện
                               //   cho số "7" mà process đã đóng, có thể đã cấp lại cho thứ khác
```

Vì vậy quy tắc là **`EPOLL_CTL_DEL` trước, `close` sau**. loopmq không `dup` socket, nhưng vẫn giữ thứ tự này (`ReapClosed`). Cùng gốc với vấn đề tái dùng fd ở [OS 05 §2](05-atomic-replace-and-socket-teardown.md#2-đóng-socket-close-shutdown-fin-rst): **số fd là tài nguyên được cấp lại ngay**. Thứ gì sống lâu hơn kết nối (response tới muộn, timer) phải tham chiếu bằng một id không bao giờ dùng lại (`ConnId`), không bằng số fd.

## 3. Đánh thức loop từ thread khác

Loop có thể đang ngủ trong `epoll_wait(timeout=-1)`. Thread lưu trữ vừa fsync xong cần loop gửi ACK. Có ba cách kinh điển:

| Cơ chế | Cách dùng | Ghi chú |
|---|---|---|
| **eventfd** (Linux) | `write(efd, &1, 8)` để báo; loop đăng ký `efd` với EPOLLIN và `read` để reset | Một bộ đếm 64-bit trong kernel, một fd, không có buffer bị đầy. loopmq dùng cách này |
| self-pipe | `write(pipe[1], "x", 1)`; loop đọc `pipe[0]` | Kiểu cũ, chạy mọi POSIX; pipe đầy thì `write` phải non-blocking để không treo |
| cặp socket loopback (Windows) | `send` 1 byte trên kết nối TCP tới chính mình | `WSAPoll` chỉ nhận socket, không có pipe hay eventfd |

Hàng đợi việc đi kèm (`posted_`) được bảo vệ bằng mutex. Hai tối ưu và một bẫy:

- **Gộp đánh thức:** cờ `wake_pending_`. Chỉ `Post` đầu tiên kể từ lần loop rút hàng đợi mới tốn syscall. Loop phải reset cờ **trong cùng vùng khóa** với lúc lấy hàng đợi. Nếu reset sau khi nhả khóa, một `Post` chen vào giữa sẽ thấy cờ còn `true`, không đánh thức, và task nằm chờ tới sự kiện I/O kế tiếp (có thể là mãi mãi).
- **Bẫy lúc dừng:** `Stop()` đóng eventfd sau khi join loop. Nếu `Post` kiểm tra "đang chạy" rồi nhả khóa rồi mới `write`, nó có thể ghi vào một số fd đã bị đóng và **cấp lại cho file khác**: ghi 8 byte rác vào file người khác. loopmq kiểm tra và `write` trong cùng một vùng khóa với `Stop()`.

Chiều ngược lại (loop → thread lưu trữ) dùng `std::condition_variable`. Trên Linux nó là futex: thread ngủ trong `futex_wait`, và `notify_one` → `futex_wake` là một syscall khi có thread đang chờ. Điều kiện chờ phải là một **predicate** (`wait(lock, [&]{ return stop || !dirty.empty(); })`) vì có *spurious wakeup* (thức dậy không vì ai báo), và vì `notify` có thể tới **trước** khi thread kịp ngủ (predicate kiểm tra lại trạng thái thật).

## 4. Timer trong event loop

Không có thread nào ngủ thay cho mỗi Fetch đang chờ. Thay vào đó:

```
timeout của epoll_wait = (hạn sớm nhất trong min-heap) − now, làm tròn LÊN tới ms
sau mỗi lần thức: pop mọi timer có hạn ≤ now và chạy
```

- **Làm tròn lên:** `epoll_wait` nhận ms nguyên. Còn 0,4 ms mà làm tròn xuống thành 0 thì vòng lặp quay rỗng cho tới khi hạn tới, chiếm 100% một lõi.
- **Đồng hồ:** dùng `steady_clock` (CLOCK_MONOTONIC), không dùng giờ hệ thống. NTP chỉnh giờ hoặc ai đó đổi giờ không được làm timer bắn sớm hay muộn hàng giờ.
- **Hủy lười:** xóa khỏi giữa heap là O(n). Chỉ xóa callback và bỏ qua phần tử khi nó tới hạn. Linux kernel dùng *timer wheel* (băm theo khe thời gian) cho hàng triệu timer TCP; Netty, Kafka (`TimingWheel` cho request treo như Fetch chờ) cũng vậy. Với vài nghìn timer, heap là đủ.
- Có thể thay bằng `timerfd_create`: kernel giữ timer, loop đăng ký timerfd vào epoll như một fd bình thường. Hữu ích khi có nhiều nguồn sự kiện. Một heap trong user space thì ít syscall hơn.

Windows: độ phân giải mặc định của bộ lập lịch là 15,6 ms (64 Hz). `Sleep(1)` thường ngủ ~15,6 ms nếu không có ai gọi `timeBeginPeriod(1)`. Đó là lý do client "hỏi rồi ngủ 1 ms" trên Windows cho độ trễ tệ hơn nhiều so với tưởng tượng ([loopmq 02 §8](../loopmq/02-event-loop-group-commit.md#8-số-đo)). Long-poll không ngủ theo timer, nên không bị ảnh hưởng.

## 5. SIGPIPE: một client ngắt kết nối có thể giết cả server

Ghi vào một kết nối TCP mà bên kia đã đóng (đã nhận RST): lần `write`/`send` đầu có thể thành công (dữ liệu vào buffer), lần sau kernel gửi **SIGPIPE** cho process. Hành động mặc định của SIGPIPE là **kết thúc process**, không core dump, không log, chỉ có exit code 141 (128 + 13).

| Cách chặn | Phạm vi |
|---|---|
| `send(fd, buf, n, MSG_NOSIGNAL)` | Từng lời gọi (Linux, BSD mới). `send` trả `-1`/`EPIPE`. loopmq dùng cách này |
| `signal(SIGPIPE, SIG_IGN)` | Cả process; thư viện nào trong process cũng hưởng |
| `setsockopt(SO_NOSIGPIPE)` | Từng socket (macOS/BSD) |

Windows không có signal, `send` chỉ trả lỗi `WSAECONNRESET`. Đó là lý do lỗi này **không bao giờ lộ ra khi phát triển trên Windows**. Broker giai đoạn 3 có lỗi này mà test không bắt được. Một test đặt client ngắt giữa lúc chờ ([test long-poll §3](../loopmq/02-event-loop-group-commit.md#11-test-list-giai-đoạn-4)) chạy trên Linux là cách bắt nó.

## 6. WSAPoll và IOCP

| | `WSAPoll` | IOCP |
|---|---|---|
| Mô hình | readiness: "socket này đọc được rồi", ứng dụng tự gọi `recv` | completion: ứng dụng nộp `WSARecv` kèm buffer, kernel báo "đã đọc xong N byte vào buffer của bạn" |
| Chi phí mỗi lần chờ | O(số socket) | O(số completion) |
| Giống trên Linux | `poll` | `io_uring` |
| Code | Gần như y hệt `poll` | Phải giữ buffer sống tới khi completion về; huỷ (`CancelIoEx`) cũng là một completion |

loopmq dùng `WSAPoll` trên Windows để **một** event loop chạy được trên cả hai hệ điều hành bằng cùng một code ([poller.cpp](../../loopmq/src/network/poller.cpp)). Windows là môi trường dev ở đây, không phải production. Nếu cần chạy production trên Windows thì phải dùng IOCP. Lịch sử: `WSAPoll` từng có lỗi không báo khi `connect` thất bại (Microsoft sửa trên Windows 10 2004). Lỗi đó không ảnh hưởng tới server chỉ `accept`.

## 7. Sanitizer: chúng làm gì, và vì sao TSan cần tắt ASLR

| | Cách hoạt động | Bắt được trong giai đoạn 4 |
|---|---|---|
| **ASan** | Mỗi 8 byte bộ nhớ có 1 byte *shadow* ghi trạng thái; trình biên dịch chèn kiểm tra shadow trước mỗi lần đọc/ghi; vùng đỏ quanh mỗi khối và *quarantine* cho bộ nhớ đã `free` | use-after-free (ví dụ đóng `Conn` khi còn tham chiếu), tràn buffer khi cắt frame |
| **UBSan** | Chèn kiểm tra cho hành vi không xác định: tràn số có dấu, dịch bit quá độ rộng, căn chỉnh sai | parse giao thức với độ dài rác |
| **TSan** | Mỗi lần truy cập bộ nhớ ghi vào shadow (thread, đồng hồ vector); hai truy cập từ hai thread, ít nhất một là ghi, không có quan hệ *happens-before* (mutex, atomic, join) → báo data race | truy cập `Partition` từ loop và thread lưu trữ, hàng đợi `Post`, cờ `running_` |

TSan đặt shadow memory ở những vùng địa chỉ **cố định** rất lớn. Kernel ≥ 6.x trên Ubuntu 24.04 đặt `vm.mmap_rnd_bits=32`: mmap ngẫu nhiên đủ rộng để thư viện có thể rơi vào vùng TSan đã dành, nên process chết ngay khi khởi động (`FATAL: ThreadSanitizer: unexpected memory mapping`, hoặc segfault như lần chạy đầu ở đây). Có hai cách chữa:

- `setarch $(uname -m) -R ./mq_tests`: tắt ASLR cho riêng process. Cần syscall `personality`, mà profile seccomp mặc định của Docker chặn; trong container phải chạy với `--security-opt seccomp=unconfined`.
- `sysctl vm.mmap_rnd_bits=28`: cho cả máy. CI làm cách này (runner là VM dùng một lần).

TSan **không** chứng minh là không có race. Nó chỉ thấy những interleaving đã thực sự xảy ra khi chạy. Vì vậy các test cố tạo tranh chấp: 8 producer cùng một partition, `debug_sync_delay_ms` để mở rộng cửa sổ, `Stop()` khi còn việc đang chờ.

## Câu hỏi tự kiểm tra

1. Một gói TCP tới socket đã đăng ký epoll. Kể theo thứ tự các hàm và cấu trúc trong kernel cho tới khi `epoll_wait` trả về.
2. Vì sao phải `EPOLL_CTL_DEL` trước `close`? Cho một ví dụ có `dup` hoặc `fork` mà đảo thứ tự gây lỗi.
3. Cờ `wake_pending_` phải được reset ở đâu? Mô tả interleaving làm mất một lần đánh thức nếu reset sai chỗ.
4. Server chạy tốt trên Windows nhiều tháng, lên Linux thì thỉnh thoảng biến mất không để lại log, exit code 141. Bạn nghĩ tới gì đầu tiên?
5. So sánh heap, timer wheel và `timerfd`. Khi nào chọn cái nào?
6. Vì sao TSan cần vùng địa chỉ cố định, và vì sao điều đó va chạm với ASLR?
