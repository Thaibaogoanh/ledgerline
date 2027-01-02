# loopdb — tổng quan và luồng chạy

[Mục lục docs](../README.md) · Tiếp: [02 — Storage và hệ điều hành](02-storage-and-os.md)

loopdb là database quan hệ nhỏ viết từ đầu bằng Rust, **không phụ thuộc thư viện nào** (kể cả checksum). Mục tiêu: chạy được sổ cái (ledger) của sàn giao dịch qua JDBC, và mọi tầng đều đọc hiểu được từ trên xuống dưới.

## 1. Các tầng

```
   psql / JDBC / pgclient.py  ── TCP, giao thức PostgreSQL v3
                    │
   ┌────────────────▼─────────────────┐
   │ pgwire.rs  mỗi kết nối 1 thread   │  docs 08
   └────────────────┬─────────────────┘
   ┌────────────────▼─────────────────┐
   │ sql/       lexer → parser → plan  │  docs 07
   │            → exec ; session       │  catalog trong B+tree trang 1
   └────────────────┬─────────────────┘
                    │
   ┌────────────────▼─────────────────┐
   │ btree.rs   B+tree: key → value    │  không biết gì về file, WAL, cache
   └────────────────┬─────────────────┘
                    │  PageRead / PageWrite  (store.rs)
   ┌────────────────▼─────────────────┐
   │ db.rs      ReadTxn / WriteTxn     │  snapshot, single writer, commit,
   │            snapshot, checkpoint   │  checkpoint
   └───────┬─────────────┬────────────┘
           │             │
   ┌───────▼──────┐ ┌────▼─────────┐
   │ cache.rs     │ │ wal.rs       │  WAL: ảnh trang + frame commit
   │ CLOCK        │ │ recovery     │
   └───────┬──────┘ └────┬─────────┘
           │             │
   ┌───────▼─────────────▼────────────┐
   │ page.rs (8 KiB + CRC-32)          │
   │ fileio.rs (pread/pwrite, fsync)   │
   └───────────────┬──────────────────┘
                   ▼
        hệ điều hành: page cache, fsync, đĩa
```

| File | Dòng | Trách nhiệm | Doc |
|---|---|---|---|
| `fileio.rs` | 81 | Đọc/ghi theo offset trên Linux và Windows; fsync thư mục | [02](02-storage-and-os.md) |
| `crc32.rs` | 79 | CRC-32 bảng tra | [02](02-storage-and-os.md#5-checksum-phát-hiện-torn-write-và-bit-rot) |
| `page.rs` | 127 | Trang 8 KiB, header, checksum | [02](02-storage-and-os.md) |
| `wal.rs` | 262 | Định dạng WAL, ghi commit, khôi phục, reset | [03](03-wal-and-recovery.md) |
| `cache.rs` | 164 | Cache trang dùng chung, thay trang CLOCK | [04](04-transactions-and-snapshots.md#5-cache-trang-và-clock) |
| `db.rs` | 565 | Mở DB, snapshot, giao dịch, commit, checkpoint | [03](03-wal-and-recovery.md), [04](04-transactions-and-snapshots.md) |
| `store.rs` | 43 | Giao diện trang giữa giao dịch và cấu trúc dữ liệu | [04](04-transactions-and-snapshots.md) |
| `btree.rs` | 667 | B+tree; đọc zero-copy qua `View`, chèn tại chỗ | [05](05-btree.md) |
| `sql/` | ~5.000 | Lexer, parser, catalog, planner, executor, session | [07](07-sql-layer.md) |
| `pgwire.rs` | 711 | Giao thức PostgreSQL v3, mỗi kết nối một thread | [08](08-pg-wire-protocol.md) |
| `bin/loopdb-server.rs` | 94 | Chương trình server | [08](08-pg-wire-protocol.md) |

## 2. File trên đĩa

| File | Nội dung | Khi nào thay đổi |
|---|---|---|
| `ledger.db` | Mảng các trang 8 KiB. Trang `i` nằm ở byte `i × 8192`. Trang 0 là meta, trang 1 là gốc B+tree catalog | Chỉ khi **checkpoint** |
| `ledger.db-wal` | Header 32 byte + các frame (24 byte header + 8 KiB ảnh trang) | Mỗi lần **commit** (append) và khi checkpoint reset |

Điểm cần nhớ: **commit không ghi vào `ledger.db`**. Commit chỉ append vào WAL rồi fsync. File chính được cập nhật sau đó, theo lô, bởi checkpoint.

## 3. Luồng ghi: từ `insert` tới đĩa

```
App                  WriteTxn               WAL file           OS / đĩa
 │ begin_write()        │                       │                   │
 │─────────────────────►│ chiếm slot writer      │                   │
 │                      │ đăng ký snapshot S    │                   │
 │ tree.insert(k, v)    │                       │                   │
 │─────────────────────►│ page_mut(p):          │                   │
 │                      │  lần đầu → copy trang │                   │
 │                      │  từ snapshot vào      │                   │
 │                      │  dirty (copy-on-write)│                   │
 │                      │ sửa bản copy          │                   │
 │ commit()             │                       │                   │
 │─────────────────────►│ seal: tính CRC từng trang                  │
 │                      │ append_txn ──────────►│ 1 lệnh write()    │
 │                      │                       │──────────────────►│ vào page cache
 │                      │ thêm vào WAL index,   │                   │
 │                      │ mx = frame cuối, cache│                   │
 │                      │ nhả slot writer       │                   │
 │                      │ wait_durable ────────►│ fsync chung ─────►│ ép xuống đĩa
 │                      │                       │◄──────────────────│ xong
 │◄─────────────────────│ durable = frame cuối  │                   │
```

1. **`begin_write`** (`db.rs`): chờ slot writer duy nhất (tối đa `writer_wait`, mặc định 5 giây; quá hạn thì `Error::Busy`). Ghi nhận snapshot hiện tại.
2. **Sửa trang**: B+tree gọi `page_mut(id)`. Lần đầu chạm trang, giao dịch sao chép phiên bản trong snapshot vào bộ nhớ riêng (`dirty`). Mọi sửa đổi chỉ nằm ở bản sao này, **người khác không thấy**.
3. **`commit`**:
   - tính CRC cho từng trang bẩn (`seal`);
   - ghi mọi trang bẩn thành các frame liên tiếp trong **một lệnh `write`**, frame cuối mang dấu commit (kích thước DB);
   - thêm frame mới vào WAL index trong RAM, tăng `mx`, rồi **nhả slot writer**. Writer kế tiếp thấy dữ liệu này, reader thì chưa;
   - chờ **fsync** WAL, dùng chung với các giao dịch khác ([loopdb 11](11-group-commit.md)). Đây là điểm "commit bền": `commit()` chỉ trả `Ok` sau bước này, và từ lúc này reader mới thấy dữ liệu;
   - nếu WAL đã có ≥ `checkpoint_after_frames` frame thì giao dịch giữ slot, chờ fsync, checkpoint, rồi mới nhả slot.
4. **Rollback**: chỉ việc bỏ `dirty`. Không có gì trên đĩa cần hoàn tác, vì trang chưa commit không bao giờ rời RAM.

## 4. Luồng đọc

```
tree.get(k)
  └─ txn.page(id)
       ├─ WriteTxn: trang có trong dirty? → dùng bản riêng
       └─ db.read_page(snapshot, id)
            ├─ WAL index: frame mới nhất của trang id có số ≤ snapshot.mx?
            │    ├─ có (g)    → khóa cache (id, g)
            │    └─ không     → khóa cache (id, 0) = bản trong file chính
            ├─ cache hit → trả Arc<Page>
            └─ cache miss → pread từ WAL hoặc file chính
                          → kiểm CRC → bỏ vào cache → trả
```

Không lần đọc nào phải chờ writer. Writer không bao giờ sửa một phiên bản đã công bố; nó chỉ thêm phiên bản mới.

## 5. Luồng khởi động (recovery)

```
Database::open
  ├─ mở ledger.db (tạo nếu chưa có, fsync thư mục)
  ├─ Wal::open
  │    ├─ header hỏng/không có → WAL rỗng mới
  │    └─ quét frame: hợp lệ (salt đúng, CRC đúng)?
  │         ├─ gom vào "đang chờ"; gặp frame commit → chuyển "đang chờ" thành "đã commit"
  │         └─ frame hỏng hoặc thiếu → dừng; cắt phần đuôi
  ├─ dựng WAL index từ các frame đã commit
  ├─ DB rỗng → initialize (trang meta + catalog)
  ├─ kiểm tra trang meta (magic, version)
  └─ WAL còn frame → checkpoint ngay
```

Chi tiết và lý do đúng: [03 — WAL và khôi phục](03-wal-and-recovery.md).

## 6. Luồng checkpoint

```
checkpoint (giữ slot writer)
  ├─ limit = min(snapshot của reader cũ nhất, mx)
  ├─ với mỗi trang: phiên bản mới nhất có frame ≤ limit, chưa chép
  │    └─ đọc từ WAL → pwrite vào ledger.db tại id × 8192
  ├─ fsync ledger.db
  ├─ xóa bản cũ (id, 0) khỏi cache
  └─ đã chép hết và không reader nào cần frame cũ?
       └─ reset WAL (salt mới, giữ file, 03 §5.1), xóa WAL index
```

Reader chạy lâu sẽ chặn việc reset WAL, nên WAL cứ dài ra. PostgreSQL gặp đúng vấn đề này: một transaction mở lâu làm VACUUM không dọn được và bảng bị "bloat". Xem [04](04-transactions-and-snapshots.md#4-reader-chạy-lâu).

## 7. Đã chứng minh được gì (số đo thật)

| Kiểm chứng | Kết quả | Cách chạy |
|---|---|---|
| B+tree so với `BTreeMap` | 6 seed × 25 lần khởi động lại, có rollback, checkpoint và cache nhỏ: khớp hoàn toàn | `cargo test --release --test btree_model` |
| WAL bị cắt ở 60 vị trí ngẫu nhiên | Mở lại luôn đúng trạng thái commit đầy đủ cuối cùng | `cargo test --release --test recovery` |
| Lật 1 bit giữa một commit | Commit đó và mọi commit sau bị loại, phần trước còn nguyên | như trên |
| Mutation test | Cố tình nhận frame chưa commit → test khôi phục đỏ | xem [06](06-testing.md) |
| Kill cứng tiến trình | 200 lần kill, 35.334 giao dịch đã ACK: 0 mất, 0 dở dang; khôi phục p50 30 ms, p99 74 ms | `cargo run --release --bin loopdb-crashtest -- <dir> 200` |
| Snapshot | Reader cũ thấy dữ liệu cũ sau khi writer commit; 4 reader song song không bao giờ đọc thấy trạng thái nửa vời | `cargo test --release --test snapshots` |

Máy đo: laptop Windows, NTFS, ngày 2026-12-02. Trên Linux số liệu khác; CI chạy cả hai.

## 8. Giới hạn đã biết (cố ý, ghi rõ để bảo vệ trong phỏng vấn)

| Giới hạn | Vì sao chấp nhận | Hướng nâng cấp |
|---|---|---|
| Một writer tại một thời điểm | Đơn giản và đúng tuyệt đối (lịch sử ghi tuần tự). SQLite, LMDB, DuckDB cũng vậy | MVCC theo dòng + khóa dòng như PostgreSQL |
| Giao dịch ghi lớn phải nằm vừa RAM | Trang chưa commit không được rời RAM (no-steal) | Cho phép "steal" + undo log (ARIES) |
| Ô (cell) ≤ ~2 KiB | Bảo đảm split luôn vừa trang | Trang tràn (overflow) như TOAST của PostgreSQL |
| Xóa không gộp node | Đúng nhưng tốn chỗ | Gộp/mượn khi node vơi, hoặc dọn kiểu VACUUM |
| Không tái dùng trang trống | File chỉ lớn lên | Free list trong trang meta |
| Split, xóa, ghi đè vẫn giải mã cả node rồi mã hóa lại (đọc và chèn thường đã làm tại chỗ) | Code ngắn, dễ kiểm chứng | Xóa slot tại chỗ, nén cell area lười |
