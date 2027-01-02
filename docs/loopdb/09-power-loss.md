# loopdb 09: Mô phỏng mất điện: ghi lại I/O, dựng lại đĩa sau khi cắt điện

[Mục lục tài liệu](../README.md) · [loopdb 02: storage và OS](02-storage-and-os.md) · [loopdb 03: WAL và khôi phục](03-wal-and-recovery.md) · [OS 02: page cache và fsync](../os/02-page-cache-and-fsync.md) · [ledger 03: chaos §6](../ledger/03-chaos-testing.md#6-giới-hạn-kill--9-chưa-phải-mất-điện)

Code: [fileio.rs `trace`](../../loopdb/src/fileio.rs), [tests/power_loss.rs](../../loopdb/tests/power_loss.rs).

## 1. Lỗ hổng mà các test trước không lấp được

Crash harness (200 lần kill) và chaos test (kill -9 cả ba tiến trình) đều giết **process**. Khi đó, mọi thứ process đã `write()` vẫn nằm trong **page cache của kernel** và sẽ được ghi xuống đĩa sau. Vì vậy, nếu ai đó xoá một lệnh `fsync`, cả hai bộ test **vẫn xanh**. Chúng chứng minh logic khôi phục, không chứng minh fsync được gọi đúng chỗ.

Mất điện thì khác: page cache biến mất, chỉ còn những gì đã fsync, cộng thêm một phần **bất kỳ** của những gì chưa fsync. Có thể còn, có thể mất, có thể **rách** (một lần ghi 8 KiB mà chỉ vài sector 512 byte xuống được đĩa).

Có ba cách kiểm chứng:

| Cách | Ưu | Nhược |
|---|---|---|
| Reset cứng VM (Hyper-V "Turn Off", `virsh destroy`) | thật nhất: kernel, FS, ổ ảo | chậm (mỗi lần cắt là một lần boot), ít điểm cắt, khó tái lập |
| FS hoặc thiết bị giả lập: LazyFS (FUSE), `dm-log-writes` / `dm-flakey` | thật ở tầng FS, dùng được với binary bất kỳ | chỉ chạy trên Linux, cần quyền root/FUSE, khó chạy trên CI dùng chung |
| **Ghi lại rồi phát lại thao tác I/O** (ý tưởng của ALICE, OSDI '14; `dm-log-writes` làm việc tương tự ở tầng block) | chạy được ở mọi nơi, **mọi** điểm cắt, tất định, nhanh | mô hình hoá FS (xem §5), chỉ thấy I/O đi qua lớp trace |

loopdb chọn cách 3. Nó chạy trong `cargo test` trên Linux lẫn Windows của CI, và đã kiểm thử mọi điểm cắt chứ không phải vài chục lần reset ngẫu nhiên.

## 2. Ghi lại: một lớp trace mỏng trong `fileio`

Mọi thao tác làm thay đổi file của loopdb đều đi qua 3 hàm:

```rust
write_all_at_traced(file, path, buf, offset)   // pwrite
set_len_traced(file, path, len)                 // ftruncate
sync_traced(file, path, data_only)              // fsync / fdatasync
```

Mỗi hàm làm thao tác thật trước, rồi (nếu trace đang bật) ghi một `Op` vào danh sách chung của process. Khi trace tắt, chi phí chỉ là **một lần đọc atomic `Relaxed`** cho mỗi lần ghi. Test thêm `Op::Mark(n)` ngay sau khi `commit()` của giao dịch n trả về, tức là thời điểm loopdb báo ACK.

Trace chỉ nhận đường dẫn nằm dưới thư mục do test chỉ định, nên các test khác chạy song song trong cùng process không làm bẩn nó. Một `grep` trên `src/` xác nhận không còn lời gọi `write_all_at`, `set_len` hay `sync_*` nào đi vòng qua lớp trace. Ngoại lệ duy nhất là `sync_parent_dir` (fsync thư mục); xem §5.

Workload: 40 giao dịch, mỗi giao dịch chèn 3 khóa (value 300 byte, đủ để tách lá B+tree) và ghi đè hàng `counter = n`. `checkpoint_after_frames = 6`, nên checkpoint (ghi trang vào file main, fsync, rồi reset WAL) xảy ra liên tục. Trace thu được:

```
222 op: 97 write, 70 fsync (14 trên file main), 15 lần reset WAL
```

Từ khi có group commit, test này còn một bản nhiều luồng, và mỗi `Sync` chỉ tính những op xảy ra trước khi nó bắt đầu; xem [loopdb 11 §6](11-group-commit.md#6-kiểm-chứng).

## 3. Phát lại: dựng đĩa sau khi cắt điện

Với điểm cắt `c` (cắt điện ngay sau `ops[c-1]`), nội dung mỗi file được tính như sau:

```
op của file f, trước lần fsync CUỐI của f trước c   → chắc chắn trên đĩa
op của f sau lần fsync đó, trước c                  → mỗi op: còn / mất / (write) rách theo sector 512 B
```

Mỗi điểm cắt được thử với:

- **AllLost**: mất mọi thứ chưa fsync (đúng kịch bản tệ nhất cho độ bền);
- **AllKept**: giữ hết (giống kill -9);
- **3 tổ hợp ngẫu nhiên có seed**: mỗi op chưa fsync mất với xác suất ¼, rách với xác suất ¼ (giữ một tập con ngẫu nhiên các sector), còn lại giữ nguyên.

`222 điểm cắt × 5 = 1.115 trạng thái đĩa`. Với mỗi trạng thái, test ghi các file ra một thư mục mới, gọi `Database::open` (bước khôi phục chạy ở đây), rồi kiểm tra:

1. **Bền:** mọi giao dịch đã có `Mark` trước điểm cắt đều còn đủ 3 khóa, đúng giá trị.
2. **Nguyên tử, không lỗ hổng:** mỗi giao dịch có đủ 3 khóa hoặc không có khóa nào. Các giao dịch còn lại tạo thành một **tiền tố** 1..m của thứ tự commit (không có kiểu "mất giao dịch 7 nhưng còn giao dịch 8").
3. **Không có trang cũ:** `counter` = m. Nếu khôi phục ghép một trang cũ vào, hàng này sẽ lệch.
4. `open` không được lỗi.

## 4. Test có cắn không: mutation

| Mutation | Kết quả |
|---|---|
| Commit bỏ `fdatasync` (ACK trước khi WAL bền) | **đỏ**: `cut 6/181 AllLost: acked txn 1 lost` |
| Checkpoint bỏ `fsync` file main rồi vẫn reset WAL | **đỏ**: `cut 21/208 AllLost: acked txn 3 lost`. Trang chỉ còn trong page cache, còn bản trong WAL đã bị xoá |
| Code đúng | xanh: 1.115 trạng thái |

Cả hai mutation đều làm chaos test và crash harness **xanh**, vì kill -9 giữ page cache. Đây chính là lớp lỗi mà test này được viết ra để bắt.

Một chi tiết khi viết test: bản đầu kiểm tra điều kiện tiền đề "workload checkpoint ≥ 4 lần" bằng cách đếm fsync trên file main. Mutation 2 xoá chính các fsync đó, nên test đỏ ở **điều kiện tiền đề** chứ không phải ở phần kiểm tra khôi phục: đỏ, nhưng vì lý do sai. Đã đổi sang đếm số lần reset WAL (`set_len(0)`; từ M10e là lần ghi header ở offset 0, vì reset không cắt file nữa), và mutation 2 giờ đỏ ở đúng chỗ. Bài học: khi chạy mutation, phải đọc test đỏ **ở dòng nào**, không chỉ đọc chữ FAILED.

**Mutation không bị bắt (và vì sao điều đó đúng):** cho `reset` dùng lại salt cũ thay vì salt mới. Đã chạy: test vẫn xanh (1.115 trạng thái), vì `reset` fsync ngay sau `set_len(0)` và ghi header, nên cửa sổ mà frame cũ "sống lại" chỉ nằm giữa ba lời gọi đó. Ở đúng cửa sổ ấy, frame cũ lại chính là nội dung đã checkpoint vào file main, nên phát lại chúng không đổi gì. Salt mới vẫn đáng giữ: nó bảo vệ trước những FS ghi metadata (kích thước file) theo thứ tự khác với dữ liệu, điều mà mô hình ở đây không giả lập. Từ M10e ([loopdb 03 §5.1](03-wal-and-recovery.md)) reset không cắt file nữa, nên frame cũ luôn còn nằm trong file, và mutation này giờ **bị giết**: cả hai test mất điện đỏ ở phần kiểm tra (một giao dịch đã ACK bị mất), cùng hai test trong `wal.rs`.

## 5. Mô hình này giả định gì

| Giả định | Thực tế | Hệ quả |
|---|---|---|
| Tên file (tạo mới) luôn bền | Linux: cần fsync thư mục (`sync_parent_dir` làm điều này) | không kiểm `sync_parent_dir`; nó vẫn chỉ được bảo vệ bằng code review |
| Mỗi file bị cắt **độc lập** | FS thật có thể có quan hệ thứ tự giữa các file (ext4 `data=ordered`) | mô hình **rộng hơn** thực tế: cho phép nhiều trạng thái hơn, nên an toàn |
| fsync / fdatasync là rào chắn hoàn toàn cho dữ liệu **và kích thước** file đó | đúng với ext4/XFS/NTFS khi ổ đĩa tôn trọng flush | ổ đĩa "nói dối" về flush (cache ghi không có tụ) thì không phần mềm nào cứu được |
| Rách ở đơn vị 512 byte, sector giữ nguyên hoặc mất | ổ hiện đại thường ghi nguyên tử 4 KiB; có ổ ghi "nửa sector" | 512 B là giả định khắt khe hơn 4 KiB |
| Op chưa fsync được giữ theo **tập con, đúng thứ tự** | page cache có thể ghi xuống theo thứ tự bất kỳ, và một trang chỉ mang nội dung mới nhất | tập con bao gồm cả "bản ghi sau xuống trước"; không bao gồm "trang mang nội dung cũ hơn" sau khi đã ghi đè trong cùng cửa sổ. Với WAL chỉ-ghi-thêm thì hai cách này tương đương |
| Chỉ thấy I/O của loopdb | — | lỗi kernel hoặc FS không nằm trong phạm vi |

Kết luận đúng mức: loopdb **gọi fsync đủ và đúng thứ tự** để chịu được mọi trạng thái mà mô hình POSIX hợp lý cho phép, ở mọi điểm của workload. Nó **chưa** được thử trên một lần cắt điện vật lý thật; muốn đi tiếp thì dùng LazyFS trên Linux, hoặc reset cứng VM như [03 §6](03-wal-and-recovery.md#kiểm-chứng-mất-điện-thật).

## 6. Chạy

```bash
cd loopdb
cargo test --release --test power_loss -- --nocapture          # 3 tổ hợp ngẫu nhiên / điểm cắt
LOOPDB_POWERLOSS_MIXES=20 cargo test --release --test power_loss  # dài hơn
```

Thời gian: khoảng 2 phút trên laptop Windows (mỗi trạng thái phải tạo, ghi rồi mở 2 file; phần lớn thời gian nằm ở FS và antivirus). Trên Linux nhanh hơn nhiều. CI chạy test này trong `cargo test --release` trên cả hai OS.

## Câu hỏi tự kiểm tra

1. Vì sao xoá một lệnh fsync không làm crash harness đỏ? Nêu chính xác thứ gì sống sót qua kill -9 mà không sống sót qua mất điện.
2. Với mutation 2, kể từng bước: trang nằm ở đâu, WAL bị xoá lúc nào, và vì sao giao dịch đã ACK biến mất sau khi cắt điện.
3. Vì sao điều kiện "các giao dịch còn lại tạo thành tiền tố của thứ tự commit" mạnh hơn chỉ kiểm "giao dịch đã ACK còn"? Cho một lỗi chỉ điều kiện thứ nhất bắt được.
4. Mô hình cắt từng file độc lập là "rộng hơn thực tế". Vì sao rộng hơn lại an toàn hơn cho kết luận của test?
5. Salt mới mỗi lần reset WAL bảo vệ khỏi tình huống nào mà mô hình ở đây không sinh ra?
