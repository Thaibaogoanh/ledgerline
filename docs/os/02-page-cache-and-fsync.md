# OS 02 — Page cache, writeback và fsync

[← OS 01](01-syscalls-and-io.md) · [Mục lục](../README.md) · Tiếp: [OS 03 — epoll và mô hình I/O](03-epoll-and-io-models.md)

## 1. Page cache là gì

Kernel dùng phần RAM rảnh để cache nội dung file, theo đơn vị trang 4 KiB. Mọi `read`/`write` thường (không `O_DIRECT`) đều đi qua đây. Trên Linux, `free -h` hiển thị nó ở cột `buff/cache`. RAM "đã dùng" nhiều vì page cache là bình thường: kernel trả lại ngay khi ứng dụng cần.

```
          ứng dụng                      kernel                         thiết bị
write() ──copy──► trang trong page cache (đánh dấu DIRTY) ──writeback──► SSD
read()  ◄─copy── trang trong page cache  ◄─────────────── readahead ──── SSD
```

## 2. Writeback: khi nào dữ liệu thật sự xuống đĩa

Trang dirty được ghi xuống bởi thread flusher của kernel khi:

| Điều kiện | Tham số Linux (mặc định) |
|---|---|
| Trang dirty quá tuổi | `vm.dirty_expire_centisecs` = 3000 (30 giây) |
| Chu kỳ thức dậy của flusher | `vm.dirty_writeback_centisecs` = 500 (5 giây) |
| Dirty vượt ngưỡng nền (bắt đầu ghi nền) | `vm.dirty_background_ratio` = 10% RAM khả dụng |
| Dirty vượt ngưỡng cứng (**chặn** tiến trình đang ghi) | `vm.dirty_ratio` = 20% |
| Ứng dụng gọi `fsync`/`fdatasync`/`sync_file_range` | — |

Hệ quả vận hành: một tiến trình ghi rất nhiều mà không fsync có thể đột ngột bị chặn khi chạm `dirty_ratio`. Từ phía ứng dụng, đó là các cú tăng vọt latency khó hiểu. Database tự gọi fsync đều đặn một phần là để tránh hiện tượng này.

## 3. Thứ tự ghi không được bảo đảm

Kernel và ổ đĩa có quyền **sắp xếp lại** các lần ghi. Ứng dụng ghi A rồi B, mất điện có thể để lại B mà không có A. Mọi giao thức bền vững đều phải dùng fsync làm **rào chắn thứ tự**:

```
ghi dữ liệu → fsync → ghi "dấu xác nhận" → fsync
```

Commit của loopdb gộp dữ liệu và dấu commit vào cùng một lần ghi, rồi dựa vào **CRC** thay cho rào chắn ở giữa. Frame commit chỉ được tin nếu CRC đúng, và mọi frame phía trước cũng phải hợp lệ. Nếu ổ đĩa ghi frame commit trước các frame dữ liệu rồi mất điện, các frame dữ liệu sẽ sai CRC, quá trình quét dừng trước frame commit, và giao dịch bị bỏ. Đây chính là cách SQLite WAL xử lý.

## 4. fsync làm gì, ở từng tầng

```
fsync(fd)
 ├─ filesystem: ghi mọi trang dirty của file → chờ I/O xong
 ├─ filesystem: ghi metadata (inode: size, mtime…); với ext4 là commit journal
 └─ block layer: gửi lệnh FLUSH CACHE (hoặc ghi có cờ FUA) cho ổ
      └─ ổ đĩa: xả cache ghi nội bộ của nó xuống NAND/đĩa từ
```

| Hàm | Khác biệt |
|---|---|
| `fsync` | Dữ liệu + toàn bộ metadata |
| `fdatasync` | Dữ liệu + metadata cần để đọc lại dữ liệu (ví dụ kích thước file khi file dài ra); bỏ mtime nên nhanh hơn khi ghi đè |
| `sync_file_range` | Chỉ khởi động hoặc chờ writeback một khoảng; **không** flush cache của ổ, nên không đủ để bảo đảm bền |
| `O_SYNC` / `O_DSYNC` | Mỗi `write` tự động như có fsync/fdatasync ngay sau |
| Windows `FlushFileBuffers` | Tương đương `fsync`; Rust `sync_data` trên Windows cũng gọi hàm này |

**File mới tạo:** fsync file chưa đủ, còn phải fsync **thư mục cha** để mục chứa tên file bền vững (ext4/xfs). `loopdb/src/fileio.rs::sync_parent_dir` làm điều này; loopmq làm tương tự từ bản sửa `fix(storage)`.

**Đổi tên nguyên tử:** mẫu ghi file an toàn là ghi `tmp` → fsync `tmp` → `rename(tmp, final)` → fsync thư mục. `rename` thay thế nguyên tử trên POSIX.

## 5. Khi fsync thất bại

- Lỗi I/O khi writeback (đĩa hỏng, hết chỗ trên thin provisioning, NFS mất kết nối…) được báo qua `fsync` trả `EIO`/`ENOSPC`.
- Trên Linux, sau khi báo lỗi, trang có thể đã bị đánh dấu sạch: dữ liệu **không** còn trong page cache để thử lại, và lần fsync sau có thể trả thành công dù dữ liệu chưa bao giờ xuống đĩa.
- Bài học (PostgreSQL 2018, "fsyncgate"): **không retry fsync**. Coi trạng thái là không biết, dừng ghi, khôi phục từ WAL. loopdb đặt cờ `poisoned`; loopmq dừng nhận ghi trên segment đó.

## 6. Đo chi phí fsync

```bash
# Linux: fio đo số lần ghi + fdatasync mỗi giây (giống commit của database)
fio --name=commit --rw=write --bs=8k --size=64m --fdatasync=1 --filename=./fio.test
# PostgreSQL có sẵn công cụ đo
pg_test_fsync
```

Số đo đã có trong dự án (Windows, NTFS, laptop): loopmq ~1.500 lần ghi + fsync mỗi giây, so với ~20.600 khi không fsync. Commit của loopdb cũng bị fsync chi phối: crash harness đạt vài trăm commit/giây mỗi tiến trình.

**Cách các hệ thống thật tăng throughput dù fsync chậm:**

| Kỹ thuật | Ý tưởng | Dùng ở |
|---|---|---|
| Group commit | Nhiều giao dịch chờ chung một lần fsync | PostgreSQL (`commit_delay`), InnoDB |
| Batch ở client | Gom nhiều message rồi mới ghi | Kafka producer (`linger.ms`) |
| Thay fsync bằng replication | ACK khi bản sao ở máy khác đã nhận vào RAM | Kafka (`acks=all`, fsync để OS lo) |
| Pin/tụ điện trên ổ | Ổ ACK ngay mà vẫn an toàn | SSD enterprise có power-loss protection |

## 7. Câu hỏi tự kiểm tra

1. Vì sao `sync_file_range` không đủ để bảo đảm commit bền?
2. Kafka mặc định không fsync mỗi message. Vậy nó bảo đảm durability bằng gì, và mất gì nếu cả cụm mất điện cùng lúc?
3. Vì sao CRC trên từng frame cho phép loopdb gộp dữ liệu và dấu commit vào một lần ghi mà vẫn an toàn?
