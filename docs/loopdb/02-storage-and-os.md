# 02 — Storage và hệ điều hành: điều gì thật sự xảy ra khi ghi một trang

[← 01 Tổng quan](01-overview.md) · [Mục lục](../README.md) · Tiếp: [03 — WAL và khôi phục](03-wal-and-recovery.md)

Tài liệu này đi từ dòng code `write_all_at(...)` xuống tới đĩa. Phần nền chung cho mọi thành phần nằm ở [os/02 — page cache và fsync](../os/02-page-cache-and-fsync.md); ở đây tập trung vào các quyết định của loopdb.

## 1. Vì sao dùng trang cố định 8 KiB

- **Đơn vị I/O khớp phần cứng và OS.** Ổ SSD/NVMe đọc ghi theo trang nội bộ 4–16 KiB; page cache của Linux và Windows quản lý theo trang 4 KiB. Một trang database 8 KiB đúng bằng 2 trang OS, và luôn nằm ở offset chia hết cho 8192, nên không bao giờ vắt ngang một ranh giới trang OS một cách lệch lạc.
- **Địa chỉ hóa đơn giản.** Trang `i` nằm ở byte `i × 8192`. Không cần bảng ánh xạ.
- **Cache theo trang.** Một entry trong cache = một trang, nên dễ đếm và dễ thay.
- **Fan-out B+tree.** Trang 8 KiB chứa hàng trăm key. Cây 3 tầng đủ cho hàng trăm triệu dòng, và test `tree_stays_shallow` kiểm chứng 200.000 key nằm gọn trong ≤ 3 tầng.

PostgreSQL dùng 8 KiB, InnoDB 16 KiB, SQLite mặc định 4 KiB. Trang lớn hơn thì quét tuần tự hiệu quả hơn, nhưng ghi một dòng nhỏ lại tốn hơn (write amplification).

## 2. Đọc và ghi theo offset: `pread` / `pwrite`

`fileio.rs` dùng:

| Hệ điều hành | Hàm Rust | Syscall / API bên dưới |
|---|---|---|
| Linux | `FileExt::read_exact_at` / `write_all_at` | `pread64` / `pwrite64` |
| Windows | `FileExt::seek_read` / `seek_write` | `ReadFile` / `WriteFile` kèm `OVERLAPPED.Offset` |

**Vì sao không `seek` rồi `read`:** `lseek` + `read` là hai syscall và dùng chung *con trỏ file* (file offset) của file description. Hai thread cùng làm sẽ giẫm lên nhau: thread A seek tới trang 5, thread B seek tới trang 9, thread A đọc phải trang 9. `pread` mang offset theo từng lời gọi, không chạm vào con trỏ chung. Nhờ đó nhiều reader của loopdb dùng chung một handle mà không cần khóa.

**Một lệnh `pread` đi qua những gì (Linux):**

1. Thread gọi syscall → CPU chuyển sang kernel mode (vài trăm nano-giây).
2. VFS tìm inode, gọi vào filesystem (ext4/xfs).
3. Tra **page cache** (radix tree/xarray theo offset): trang có sẵn trong RAM → copy sang buffer của user (`copy_to_user`) → trả về. Đây là trường hợp thường gặp, mất micro-giây.
4. Không có → filesystem dịch offset ra block trên đĩa → tạo request I/O → block layer → driver NVMe → thread **ngủ** cho tới khi có ngắt báo xong → copy → trả về. Mất từ hàng chục micro-giây (NVMe) tới mili-giây (HDD).

Vì vậy loopdb có **hai tầng cache**: cache của chính nó (`cache.rs`, tránh cả syscall lẫn việc kiểm CRC) và page cache của OS (tránh I/O đĩa).

## 3. `write` không có nghĩa là dữ liệu đã nằm trên đĩa

Khi `pwrite` trả về thành công, dữ liệu mới chỉ nằm trong **page cache** của kernel, được đánh dấu *dirty*. Kernel ghi nó xuống đĩa **sau**:

- trên Linux, thread flusher ghi trang dirty đã quá `vm.dirty_expire_centisecs` (mặc định 3000 = 30 giây), kiểm tra mỗi `vm.dirty_writeback_centisecs` (mặc định 500 = 5 giây), hoặc sớm hơn khi lượng dirty vượt `vm.dirty_background_ratio`;
- trên Windows, cache manager có cơ chế lazy writer tương tự.

| Sự cố | Dữ liệu đã `write` nhưng chưa `fsync` |
|---|---|
| Tiến trình bị kill (`kill -9`, crash, panic) | **Còn.** Nó nằm trong RAM của kernel, kernel vẫn chạy và sẽ ghi xuống sau |
| Kernel panic, mất điện, rút ổ | **Có thể mất**, và mất theo thứ tự bất kỳ |

Đây là lý do crash harness của loopdb (kill tiến trình) **chưa** chứng minh được việc chịu mất điện. Nó chứng minh logic khôi phục đúng; còn chuyện chịu mất điện dựa vào fsync đúng chỗ, và muốn kiểm chứng thì cần VM bị tắt đột ngột (xem [03 §6](03-wal-and-recovery.md#kiểm-chứng-mất-điện-thật)).

## 4. `fsync`: lời hứa duy nhất về độ bền

| Lời gọi | Linux | Windows |
|---|---|---|
| `File::sync_all()` | `fsync(fd)`: ghi dữ liệu + mọi metadata (mtime, size…) và yêu cầu ổ xả cache ghi của nó | `FlushFileBuffers` |
| `File::sync_data()` | `fdatasync(fd)`: ghi dữ liệu + metadata **cần để đọc lại dữ liệu** (kích thước file), bỏ qua mtime | cũng là `FlushFileBuffers` |

loopdb dùng:

- `sync_data` trên WAL trước khi báo commit thành công (`db.rs::wait_durable`, một lần cho cả nhóm giao dịch). File WAL dài ra, nên kích thước file cũng phải bền; `fdatasync` bảo đảm điều đó;
- `sync_all` sau checkpoint (file chính) và sau khi reset WAL;
- `sync_parent_dir` khi **tạo** file mới trên Linux. Một file mới tạo cần cả mục trong thư mục chứa nó được ghi bền. Nếu không, file đã fsync vẫn có thể "biến mất" sau khi mất điện, vì thư mục chưa ghi tên nó xuống đĩa. NTFS ghi journal cho metadata nên Windows không cần bước này.

**Cache ghi của ổ đĩa.** Ổ SSD/HDD có bộ nhớ đệm riêng. `fsync` trên Linux gửi lệnh FLUSH (hoặc ghi có cờ FUA) xuống ổ. Ổ tốt có tụ điện dự phòng (power-loss protection); ổ rẻ có thể "nói dối" rằng đã xả. Database không sửa được điều đó, chỉ ghi chú cho người vận hành.

**Chi phí đo được.** Trên máy của bạn, ở thí nghiệm của MessageQueueCplusplus: fsync sau mỗi lần ghi chỉ đạt ~1.500 lần ghi/s, không fsync đạt ~20.600 lần ghi/s. loopdb gộp cả giao dịch vào **một** `write` và **một** fsync. Muốn nhanh hơn nữa cần *group commit*: gom nhiều giao dịch của nhiều client vào một fsync. Đây là hướng nâng cấp, chưa làm.

**fsync thất bại thì sao ("fsyncgate").** Năm 2018 người ta phát hiện PostgreSQL giả định sai: nếu `fsync` lỗi thì thử lại là được. Trên Linux, khi ghi nền thất bại, kernel có thể đánh dấu trang là sạch và chỉ báo lỗi **một lần**; lần `fsync` sau trả về thành công dù dữ liệu chưa hề xuống đĩa. Cách sửa của PostgreSQL là PANIC và khôi phục từ WAL. loopdb làm tương tự ở mức đơn giản hơn: commit gặp lỗi ghi/fsync thì đặt cờ `poisoned`, và mọi giao dịch ghi sau đó trả `Error::Poisoned` cho tới khi mở lại DB (lúc đó khôi phục chạy từ WAL).

## 5. Checksum: phát hiện torn write và bit rot

**Torn write (ghi rách).** Đơn vị ghi nguyên tử mà phần cứng bảo đảm là một sector, 512 byte hoặc 4 KiB. Một trang 8 KiB gồm 2–16 sector. Mất điện giữa chừng có thể để lại trang **nửa mới nửa cũ**. Các database xử lý theo những cách khác nhau:

| Hệ thống | Cách chống torn page |
|---|---|
| PostgreSQL | `full_page_writes`: lần đầu sửa một trang sau checkpoint, ghi **cả trang** vào WAL; khôi phục ghi đè trang rách bằng bản trong WAL |
| InnoDB | Doublewrite buffer: ghi trang vào vùng phụ trước, rồi mới ghi vào chỗ thật |
| SQLite (chế độ WAL), loopdb | WAL **luôn** chứa ảnh trang đầy đủ; file chính chỉ được ghi khi checkpoint, và nếu checkpoint đứt giữa chừng thì WAL vẫn còn nguyên để chạy lại |

**Bit rot.** Dữ liệu trên đĩa hỏng dần (hiếm, nhưng có), hoặc bị lỗi firmware hay lỗi đường truyền. Mỗi trang loopdb có **CRC-32** ở 4 byte đầu, tính trên 8188 byte còn lại (`page.rs::seal`). Mọi trang đọc từ đĩa đều được kiểm (`verify`); sai thì trả `Error::Corrupt` kèm số trang, **không bao giờ trả dữ liệu sai**. Test `seal_then_verify_and_detect_bit_flip` lật một bit và kiểm tra lỗi được phát hiện.

**Vì sao CRC-32 mà không phải SHA-256.** CRC phát hiện chắc chắn mọi lỗi liên tiếp ≤ 32 bit và bỏ sót lỗi ngẫu nhiên với xác suất ~1/2³², đủ cho lỗi phần cứng; tính rất nhanh bằng bảng tra 256 phần tử (`crc32.rs`). CRC **không** chống được người cố ý sửa dữ liệu; việc đó cần mã hóa hoặc MAC, ngoài phạm vi.

## 6. Vì sao tự quản cache thay vì `mmap`

`mmap` ánh xạ file vào bộ nhớ: đọc ghi như mảng, để OS lo cache. Hấp dẫn, nhưng nghiên cứu "Are You Sure You Want to Use MMAP in Your Database Management System?" (Crotty, Leis, Pavlo — CIDR 2022) chỉ ra các vấn đề:

- **Không kiểm soát được lúc ghi xuống.** OS có thể ghi một trang bẩn xuống file chính *trước khi* WAL của nó bền, phá luật write-ahead. loopdb tránh hẳn việc này vì trang chưa commit không bao giờ nằm trong file chính.
- **Lỗi I/O thành tín hiệu.** Lỗi đọc thành `SIGBUS`, rất khó xử lý gọn.
- **Chặn bất ngờ.** Một page fault có thể chặn thread đang giữ khóa.
- **Khó mở rộng trên nhiều lõi.** Việc thu hồi trang làm phát sinh TLB shootdown.

LMDB vẫn dùng `mmap` thành công nhờ thiết kế copy-on-write đặc thù. loopdb chọn tự quản cache (`cache.rs`) để kiểm soát và giải thích được từng bước.

## 7. `O_DIRECT`: bỏ qua page cache

Mở file với `O_DIRECT` (Linux) hoặc `FILE_FLAG_NO_BUFFERING` (Windows) thì `read`/`write` đi thẳng giữa buffer của chương trình và đĩa, không qua page cache. Đổi lại, buffer, offset và độ dài phải căn theo sector. PostgreSQL mặc định dùng page cache (double buffering); InnoDB thường dùng `O_DIRECT`. loopdb hiện dùng page cache: đơn giản, và cache của OS giúp khi khởi động lại. Chuyển sang `O_DIRECT` là thí nghiệm mở rộng có thể đo được.

## 8. Câu hỏi tự kiểm tra

1. Vì sao `kill -9` giữa lúc commit không làm mất giao dịch đã ACK, ngay cả khi chưa fsync? Còn mất điện thì sao?
2. Vì sao commit của loopdb dùng `sync_data` mà vẫn an toàn dù file WAL dài ra?
3. Một trang 8 KiB bị rách khi checkpoint đang ghi vào `ledger.db`. Lần mở sau sửa nó thế nào?
4. Nếu bỏ `sync_parent_dir` khi tạo file `ledger.db-wal` trên ext4, kịch bản nào làm mất dữ liệu?
