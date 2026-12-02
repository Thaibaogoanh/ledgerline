# 06 — Kiểm thử loopdb: làm sao biết nó đúng

[← 05 B+tree](05-btree.md) · [Mục lục](../README.md)

Database sai thì sai âm thầm: không crash, chỉ trả dữ liệu sai hoặc làm mất dữ liệu sau sự cố. Vì vậy loopdb dựa vào bốn loại kiểm thử, xếp từ rẻ tới đắt.

## 1. Chạy

```bash
cd loopdb
cargo test --release                                     # 45 test, ~20 giây
cargo run --release --bin loopdb-crashtest -- ./crash 200 # 200 lần kill cứng, ~1 phút
cargo build --release
py -3 tests/diff/sqlite_diff.py --server target/release/loopdb-server --seeds 20   # so với SQLite
java -cp postgresql-42.7.7.jar tests/jdbc/JdbcSmoke.java 5433                      # cần server đang chạy
```

Kiểm thử tầng SQL và giao thức (differential với SQLite, JDBC thật, client tự viết ở mức byte) được mô tả ở [07 §8](07-sql-layer.md#8-kiểm-chứng) và [08 §4.2](08-pg-wire-protocol.md#42-kết-quả-jdbc).

Trên Windows dùng PowerShell với cùng lệnh; file thực thi là `target\release\loopdb-crashtest.exe`.

## 2. Unit test (trong `src/`)

| Test | Kiểm tra |
|---|---|
| `crc32::known_vectors` | CRC của `"123456789"` = `0xCBF43926`, giá trị chuẩn của CRC-32/ISO-HDLC |
| `page::seal_then_verify_and_detect_bit_flip` | Lật 1 bit → `Corrupt` |
| `cache::clock_keeps_hot_page_through_a_scan` | Quét lớn không đẩy trang nóng ra |
| `cache::evicted_page_stays_alive_while_referenced` | Bị loại khỏi cache vẫn đọc được nếu đang giữ `Arc` |

## 3. Model-based testing

Ý tưởng: có một **mô hình** chắc chắn đúng (`std::collections::BTreeMap`), cho cả hai nhận cùng chuỗi thao tác ngẫu nhiên, rồi so kết quả từng bước. Máy tự sinh hàng nghìn ca mà người viết không nghĩ ra. Seed cố định, nên khi lỗi xuất hiện thì chạy lại đúng y như cũ.

Test `random_operations_match_btreemap` cố ý tạo điều kiện khó: cache 16 trang (eviction liên tục), checkpoint mỗi 64 frame (reset WAL liên tục), mở lại DB mỗi vòng, rollback ngẫu nhiên, value gần giới hạn để split nhiều tầng.

## 4. Fault injection không cần process thật

`tests/recovery.rs`:

- dựng lịch sử 40 commit, ghi lại độ dài WAL và nội dung mong đợi sau mỗi commit;
- **cắt** WAL ở 60 vị trí ngẫu nhiên, mở lại, so với commit cuối cùng nằm trọn trước vị trí cắt;
- **lật một byte** giữa một commit, kiểm tra commit đó và mọi commit sau bị loại.

Cách này nhanh và lặp lại được, bao phủ đúng tình huống "đuôi WAL bị rách".

## 5. Mutation testing: test có thật sự bắt lỗi?

Test xanh chưa chắc đã có giá trị: có thể nó không kiểm tra gì. Cách kiểm: **cố tình cấy lỗi** vào code và xem test có đỏ không.

Đã làm cho loopdb (ngày 2026-12-02):

```text
Lỗi cấy: trong Wal::open, nhận cả các frame "đang chờ" (chưa có frame commit)
Kết quả: torn_wal_recovers_last_full_commit ... FAILED
Hoàn lại code: test xanh trở lại
```

Nên lặp lại kỹ thuật này mỗi khi viết test mới cho phần quan trọng.

## 6. Crash injection với process thật

`src/bin/loopdb-crashtest.rs`:

```
cha ──spawn──► con: vòng lặp { ghi 5 key; commit(); in "ACK n" }
cha: ngủ ngẫu nhiên 30–430 ms → kill cứng con
     (TerminateProcess trên Windows, SIGKILL trên Linux: không destructor nào chạy)
cha: mở DB (khôi phục chạy) → kiểm tra:
     mọi n đã ACK: đủ 5 key                (durability)
     các n sau đó: hoặc 0, hoặc đủ 5 key   (atomicity)
```

Kết quả ngày 2026-12-02 trên laptop Windows:

```
rounds: 200, kills: 200, acked transactions verified: 35334
committed but killed before ACK (allowed): 112
durability violations: 0, atomicity violations: 0
recovery time: p50 30.3 ms, p99 73.6 ms, max 461.6 ms
```

"Committed but killed before ACK" là giao dịch mà `commit()` đã xong (fsync xong) nhưng tiến trình bị giết trước khi kịp in ACK. Dữ liệu của chúng còn đầy đủ, đúng như mong đợi: phía client không biết kết quả, nhưng database thì có. Phía client vì thế cần idempotency key khi retry; xem phần ledger ở giai đoạn 3.

Giới hạn: kill tiến trình không làm mất page cache của OS. Kiểm chứng mất điện thật được mô tả ở [03 §6](03-wal-and-recovery.md#6-kiểm-chứng).

## 7. Sẽ thêm ở giai đoạn sau

| Loại | Mục đích |
|---|---|
| Differential test SQL với SQLite | Executor trả cùng kết quả trên hàng nghìn truy vấn sinh ngẫu nhiên |
| Fuzz parser và giao thức wire | Không panic với input bất kỳ |
| Benchmark (criterion-style tự viết) | Throughput/latency so với SQLite và PostgreSQL |
| Mất điện trong VM | Kiểm chứng đường fsync |
