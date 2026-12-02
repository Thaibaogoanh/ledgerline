# OS 01 — Syscall, file descriptor và đường đi của một lệnh I/O

[Mục lục](../README.md) · Tiếp: [OS 02 — Page cache và fsync](02-page-cache-and-fsync.md)

Mọi thành phần của Ledgerline (loopdb, loopmq, gateway Java) cuối cùng đều làm việc với hệ điều hành qua **syscall**. Hiểu tầng này là hiểu vì sao một thao tác tốn 100 ns còn thao tác khác tốn 10 ms.

## 1. User mode và kernel mode

CPU có các mức đặc quyền. Code ứng dụng chạy ở **user mode** (ring 3 trên x86): không được chạm trực tiếp vào phần cứng, bảng trang hay bộ nhớ của tiến trình khác. Kernel chạy ở **kernel mode** (ring 0). Muốn đọc file, mở socket hay cấp bộ nhớ, ứng dụng phải nhờ kernel qua syscall.

```
ứng dụng: pread(fd, buf, 8192, off)
   │  glibc đặt số syscall vào rax, tham số vào rdi, rsi, rdx, r10…
   │  lệnh `syscall` → CPU chuyển sang kernel mode, nhảy tới entry point của kernel
   ▼
kernel: kiểm tra fd, quyền, địa chỉ buf hợp lệ → làm việc → đặt kết quả vào rax
   │  lệnh `sysret` → quay về user mode
   ▼
ứng dụng: nhận số byte đã đọc (hoặc -1 và errno)
```

**Chi phí:** riêng việc chuyển chế độ tốn khoảng 100–300 ns trên CPU hiện đại. Các bản vá Spectre/Meltdown (KPTI) làm con số này tăng. Đó là lý do:

- loopdb gộp mọi frame của một giao dịch vào **một** `pwrite`, thay vì mỗi trang một lần;
- producer của loopmq gom message thành batch;
- `io_uring` (xem [OS 03](03-epoll-and-io-models.md)) gom nhiều thao tác I/O vào một lần vào kernel.

Trên Windows, khái niệm tương tự: API Win32 (`ReadFile`) gọi xuống `ntdll.dll` (`NtReadFile`), rồi vào kernel qua `syscall`.

## 2. File descriptor và handle

`open()` trả về một số nguyên nhỏ: **file descriptor** (fd). Ba tầng phía sau:

```
tiến trình: bảng fd   [0]=stdin [1]=stdout [2]=stderr [3]──┐
                                                           ▼
kernel:      open file description (offset hiện tại, cờ O_APPEND…) ──► inode (file thật)
```

- Hai fd cùng trỏ một *open file description* (sau `dup` hoặc `fork`) thì **dùng chung offset**. Đây là lý do loopdb dùng `pread`/`pwrite` mang offset riêng, thay vì `lseek` + `read` (xem [loopdb 02 §2](../loopdb/02-storage-and-os.md#2-đọc-và-ghi-theo-offset-pread--pwrite)).
- Socket, pipe, eventfd, epoll cũng là fd. "Mọi thứ là file" giúp `epoll` theo dõi được tất cả bằng một API.
- Windows dùng **HANDLE**. `DuplicateHandle` (Rust `try_clone`) tạo handle mới trỏ cùng đối tượng file và cũng dùng chung con trỏ vị trí.

Mỗi tiến trình có giới hạn số fd (`ulimit -n`, thường 1024 mặc định, server đặt 65535+). Server nhiều kết nối mà quên nâng giới hạn này sẽ gặp lỗi `EMFILE` ("too many open files").

## 3. Các kiểu I/O

| Kiểu | Hành vi | Ví dụ |
|---|---|---|
| **Blocking** | Thread ngủ trong kernel tới khi có dữ liệu hoặc ghi xong | `read` trên socket mặc định; `pread` trên file |
| **Non-blocking** | Trả ngay; chưa sẵn sàng thì `EAGAIN` | socket có `O_NONBLOCK` |
| **Multiplexing (readiness)** | Một thread hỏi "trong N fd, fd nào sẵn sàng?" rồi mới đọc/ghi | `select`, `poll`, `epoll`, `kqueue` |
| **Completion** | Gửi yêu cầu I/O, kernel làm xong thì báo kết quả | `io_uring`, Windows IOCP |

Chi tiết và cách chọn: [OS 03](03-epoll-and-io-models.md).

**Điểm hay bị hiểu sai:** file thường (regular file) **luôn** được coi là "sẵn sàng". `epoll` không dùng được cho file trên đĩa (Linux trả `EPERM`); `O_NONBLOCK` cũng không làm `read` file trên đĩa thành không chặn. Muốn I/O đĩa bất đồng bộ phải dùng thread pool (cách của libuv, tokio) hoặc `io_uring`.

## 4. Đường đi của `pread` trên file (Linux)

```
pread(fd, buf, 8192, off)
 └─ VFS: fd → file → inode → address_space (page cache của file)
     ├─ trang có trong page cache?  ── có ──► copy_to_user(buf) → trả về   (~µs)
     └─ không:
         ├─ filesystem (ext4/xfs) dịch offset file → block trên đĩa (extent tree)
         ├─ cấp trang trong page cache, tạo bio → block layer (scheduler, merge)
         ├─ driver NVMe: ghi lệnh vào submission queue, gõ doorbell
         ├─ thread NGỦ (context switch sang việc khác)
         ├─ ổ xong → ngắt → driver đánh thức thread
         └─ copy_to_user → trả về                                    (~20 µs NVMe, ~5 ms HDD)
```

Độ trễ tham khảo (bậc độ lớn, đo lại trên máy bạn):

| Thao tác | Thời gian |
|---|---|
| Truy cập L1 cache | ~1 ns |
| Truy cập RAM | ~100 ns |
| Syscall đơn giản | ~100–300 ns |
| Context switch giữa thread | ~1–5 µs |
| Đọc 4 KiB ngẫu nhiên trên NVMe | ~20–100 µs |
| fsync trên SSD tiêu dùng | ~0,1–5 ms |
| Đọc ngẫu nhiên trên HDD | ~5–10 ms |
| Round-trip mạng trong một datacenter | ~0,5 ms |

Bảng "latency numbers" trong chương back-of-the-envelope của ByteByteGo dùng cùng ý tưởng; hãy tự đo trên máy mình thay vì thuộc lòng.

## 5. Trên Windows

| Linux | Windows |
|---|---|
| `pread`/`pwrite` | `ReadFile`/`WriteFile` với `OVERLAPPED.Offset` |
| `fsync`/`fdatasync` | `FlushFileBuffers` |
| `O_DIRECT` | `FILE_FLAG_NO_BUFFERING` (+ `FILE_FLAG_WRITE_THROUGH`) |
| `epoll` | IOCP (I/O Completion Ports), mô hình completion |
| `mmap` | `CreateFileMapping` + `MapViewOfFile` |
| fsync thư mục | Không cần (NTFS ghi journal metadata) |

`fileio.rs` của loopdb gói các khác biệt này sau cùng một hàm `read_exact_at`/`write_all_at`.

## 6. Quan sát syscall thật

```bash
# Linux: đếm syscall của crash harness
strace -f -c ./target/release/loopdb-crashtest ./crash 3
# xem từng lần pwrite + fdatasync của một commit
strace -f -e trace=pwrite64,fdatasync,fsync ./target/release/loopdb-crashtest ./crash 1
```

Trên Windows dùng Process Monitor (Sysinternals), lọc theo tên tiến trình và thao tác `WriteFile`/`FlushBuffersFile`.

## 7. Câu hỏi tự kiểm tra

1. Vì sao gộp 10 trang vào một `pwrite` nhanh hơn 10 lần `pwrite`, dù tổng số byte như nhau?
2. Hai thread dùng chung một fd, cùng gọi `lseek` rồi `read`. Kịch bản lỗi cụ thể là gì?
3. Vì sao không thể dùng `epoll` để đọc file database một cách bất đồng bộ?
