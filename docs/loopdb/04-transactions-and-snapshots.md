# 04 — Giao dịch, snapshot và cache

[← 03 WAL](03-wal-and-recovery.md) · [Mục lục](../README.md) · Tiếp: [05 — B+tree](05-btree.md)

## 1. Mô hình: một writer, nhiều reader, không ai chờ ai

| Vai | Số lượng | Thấy gì | Có chờ không |
|---|---|---|---|
| `ReadTxn` | Không giới hạn | Đúng trạng thái tại thời điểm bắt đầu (snapshot) | Không bao giờ |
| `WriteTxn` | Tối đa 1 | Snapshot lúc bắt đầu + thay đổi của chính nó | Chỉ chờ writer khác (có timeout) |

Đây là mô hình của SQLite chế độ WAL, LMDB và DuckDB. Nó khác PostgreSQL và InnoDB, vốn cho nhiều writer song song và khóa theo dòng.

**Vì sao chọn mô hình này:**

- Lịch sử ghi luôn tuần tự, nên mức cô lập đạt được là **serializable** cho mọi giao dịch: reader đọc một snapshot nhất quán, còn writer không bao giờ chạy chồng lên nhau. Không có write skew, lost update hay deadlock giữa các writer.
- B+tree không cần latch (khóa nhẹ trên trang), vì không có hai luồng cùng sửa một trang.
- Với workload sổ cái, mỗi giao dịch ghi ngắn (vài trang). Throughput bị giới hạn bởi fsync, không phải bởi việc chỉ có một writer. Muốn tăng throughput thì làm group commit ([loopdb 11](11-group-commit.md)), không cần nhiều writer.

**Cái giá:** giao dịch ghi chạy lâu sẽ chặn mọi writer khác. Client JDBC nên giữ giao dịch ngắn; `writer_wait` (mặc định 5 giây) giới hạn thời gian chờ và trả lỗi SQLSTATE `55P03` để client retry.

## 2. Snapshot là gì trong loopdb

```rust
struct Snapshot { mx: u64, db_size: u32 }
```

- `mx`: số thứ tự toàn cục của frame cuối cùng mà snapshot được thấy: với reader là frame đã **fsync** (`durable`), với writer là frame đã **append** ([loopdb 11 §3](11-group-commit.md#3-hai-mốc-thay-cho-một)). Mọi frame đều có số toàn cục tăng dần **không bao giờ quay lại**, kể cả sau khi WAL reset (`frame_base` cộng dồn).
- Đọc trang `p` ở snapshot `S`: tìm trong WAL index phiên bản của `p` có số frame lớn nhất mà ≤ `S.mx`. Không có thì lấy bản trong file chính.

```
WAL index (trang → các frame chứa phiên bản của nó)
  trang 7: [12, 31, 58]
  trang 9: [13]

Reader A: mx = 40  → đọc trang 7 ở frame 31, trang 9 ở frame 13
Reader B: mx = 60  → đọc trang 7 ở frame 58
Writer commit thêm frame 61..63 → A và B không thấy gì thay đổi
```

Vì phiên bản không bao giờ bị sửa, chỉ được thêm, nên **đọc không cần khóa dữ liệu**. Khóa duy nhất ở đường đọc là mutex ngắn quanh WAL index, giữ trong vài trăm nano-giây.

## 3. Copy-on-write ở writer

```
WriteTxn.page_mut(7)
  ├─ trang 7 đã có trong dirty? → trả &mut bản đó
  └─ chưa → đọc trang 7 theo snapshot của writer → clone 8 KiB → dirty[7]
WriteTxn.allocate()
  └─ id = db_size; db_size += 1; dirty[id] = trang trắng
```

- Reader đọc qua cache/đĩa, không bao giờ chạm `dirty` → không thấy dữ liệu chưa commit (không dirty read).
- Writer đọc trang qua `page(id)` thì ưu tiên bản trong `dirty` → thấy được thay đổi của chính nó (read-your-writes).
- Rollback = bỏ `dirty`. Giá O(số trang bẩn), không có I/O.

## 4. Reader chạy lâu

Mỗi snapshot được đăng ký trong `State.readers` (map `mx → số giao dịch`). Checkpoint chỉ chép phiên bản có frame ≤ snapshot cũ nhất, và chỉ reset WAL khi **không còn** snapshot nào cũ hơn `mx`.

Hệ quả: một reader mở rồi để quên (connection leak, báo cáo chạy 30 phút) làm WAL dài mãi và không reset được. Test `old_reader_survives_checkpoint` chứng minh cả hai mặt: reader cũ vẫn đọc đúng giá trị cũ sau 50 commit và một checkpoint, đồng thời WAL **chưa** được reset; đóng reader rồi checkpoint thì WAL về 0 frame.

PostgreSQL có đúng vấn đề này: transaction mở lâu giữ `xmin` cũ nên VACUUM không dọn được tuple chết, bảng phình to. Cách phòng ở production: `idle_in_transaction_session_timeout`, giám sát tuổi transaction cũ nhất. loopdb đưa `active_readers` vào `Stats` để giám sát được điều tương tự.

## 5. Cache trang và CLOCK

`cache.rs` giữ các phiên bản trang đã commit, theo khóa `(page id, số frame)`. Số frame bằng 0 nghĩa là bản trong file chính.

**Thay trang bằng CLOCK (second chance).** Mỗi slot có một bit "được dùng". Mỗi lần hit thì bật bit. Khi cần chỗ, "kim đồng hồ" quét vòng: gặp slot có bit bật thì tắt bit và đi tiếp; gặp slot có bit tắt thì loại slot đó.

- Xấp xỉ LRU nhưng không phải cập nhật danh sách liên kết ở **mỗi lần đọc**; một lần hit chỉ bật một bit.
- Một lần quét lớn (đọc toàn bảng) đưa vào nhiều trang chỉ dùng một lần, bit của chúng tắt, nên bị loại trước trang nóng. Test `clock_keeps_hot_page_through_a_scan` kiểm chứng điều này.

**"Pin" bằng `Arc`.** Buffer pool kinh điển có `pin_count` để không loại trang đang dùng. loopdb trả `Arc<Page>`: loại khỏi cache chỉ là bỏ một tham chiếu, và trang còn sống tới khi reader cuối cùng thả nó (test `evicted_page_stays_alive_while_referenced`). Cách này an toàn nhờ phiên bản bất biến. Buffer pool sửa trang tại chỗ (PostgreSQL) thì không dùng được cách này.

**Vì sao invalidate khi checkpoint.** Sau khi checkpoint ghi phiên bản mới của trang `p` vào file chính, entry `(p, 0)` trong cache là ảnh cũ của file chính. Nếu không xóa, sau khi WAL reset (index rỗng) reader sẽ dùng nhầm ảnh cũ đó. Code xóa entry ngay sau fsync file chính, trước khi reset.

## 6. Khóa và thứ tự khóa

| Khóa | Bảo vệ | Giữ trong bao lâu |
|---|---|---|
| `writer_busy` + `Condvar` | Slot writer duy nhất | Từ `begin_write` tới khi append xong WAL (không gồm fsync) |
| `wal_gen` (RwLock) | Không cho reset WAL khi có người đang đọc frame | Đọc: một lần đọc trang. Ghi: lúc reset |
| `state` (Mutex) | WAL index, `mx`, `db_size`, `durable`, danh sách reader; đi cùng `durable_cv` | Vài trăm ns, được nhả trong lúc fsync |
| `wal` (Mutex) | Handle ghi WAL | Một lần append hoặc reset |
| `cache` (Mutex) | Bảng cache | Một lần get/insert |

**Thứ tự luôn là:** writer → `wal_gen` → `state` → `wal` → `cache`. Mọi đường code lấy khóa theo cùng thứ tự này nên không có deadlock vòng tròn. Đây là quy tắc kinh điển: deadlock cần một chu trình chờ, và thứ tự toàn cục loại bỏ chu trình.

`WriteTxn` sở hữu `Arc<Inner>`, không mượn `MutexGuard`, nên có thể giữ qua nhiều câu lệnh SQL và chuyển giữa các thread. Server PostgreSQL wire ở giai đoạn sau cần điều này.

## 7. Kiểm chứng

| Test | Ý nghĩa |
|---|---|
| `reader_keeps_its_snapshot_while_a_writer_commits` | Không dirty read; snapshot cũ ổn định sau commit |
| `old_reader_survives_checkpoint` | Checkpoint tôn trọng reader cũ; reset khi reader đóng |
| `rollback_discards_changes` | Rollback không để lại dấu vết |
| `second_writer_waits_then_times_out` | Single writer, có timeout |
| `readers_run_in_parallel_with_a_writer` | 4 reader song song với 300 commit; mỗi snapshot luôn thấy `a == b` (hai key ghi trong cùng giao dịch), tức không bao giờ đọc nửa giao dịch |

## 8. So sánh: loopdb và PostgreSQL MVCC

| | loopdb | PostgreSQL |
|---|---|---|
| Đơn vị phiên bản | Trang | Dòng (tuple có `xmin`/`xmax`) |
| Writer song song | Không | Có, khóa theo dòng |
| Mức cô lập mặc định | Serializable (do ghi tuần tự) | Read Committed; có Repeatable Read (SI) và Serializable (SSI) |
| Dọn phiên bản cũ | Checkpoint + reset WAL | VACUUM |
| Vấn đề reader lâu | WAL không reset được | Bloat, VACUUM bị chặn |

## 9. Câu hỏi tự kiểm tra

1. Vì sao mô hình một writer cho mức serializable mà không cần khóa dòng hay phát hiện xung đột?
2. Nếu bỏ bước xóa `(p, 0)` khỏi cache khi checkpoint, test nào sẽ hỏng và hỏng thế nào?
3. Vì sao "pin bằng Arc" an toàn ở loopdb nhưng không dùng được trong buffer pool của PostgreSQL?
4. Thiết kế số frame toàn cục giải quyết lỗi gì có thể xảy ra ngay sau khi WAL reset?
