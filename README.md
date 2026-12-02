# Ledgerline

**Một sàn giao dịch chứng khoán chạy trên database và message queue tự viết từ đầu.**

Sàn khớp lệnh bằng Java (LMAX Disruptor). Sự kiện khớp lệnh đi qua **loopmq**, một message queue kiểu Kafka viết bằng C++. Sổ cái kép (double-entry ledger) của back-office nằm trên **loopdb**, một database quan hệ viết bằng Rust, không phụ thuộc thư viện nào, có WAL, khôi phục sau crash, giao dịch serializable, SQL (join, aggregate, index phụ), và nói giao thức PostgreSQL nên driver JDBC chính thức dùng được.

Mục tiêu kỹ thuật cuối cùng: **giết database hoặc message queue giữa lúc đang giao dịch, và sổ cái vẫn cân, không mất lệnh nào.**

## Kiến trúc

```
 Client ──► Gateway (Quarkus) ──► Matching engine (Java, Disruptor)       exchange/
                                         │ sự kiện khớp lệnh
                                         ▼
                                 loopmq (C++)                              loopmq/
                                         │
                                         ▼
                  Back-office (Spring): ví, sổ cái, settlement             exchange/backoffice-spring
                                         │ JDBC (giao thức PostgreSQL)
                                         ▼
                                 loopdb (Rust)                             loopdb/
```

## Trạng thái

| Thành phần | Đã có | Bằng chứng |
|---|---|---|
| loopdb — storage | Trang 8 KiB + CRC, WAL ảnh trang + khôi phục, snapshot (single writer, copy-on-write), checkpoint, cache CLOCK, B+tree zero-copy | **200 lần kill cứng, 35.334 giao dịch đã ACK, 0 mất, 0 dở dang**; khôi phục p50 30 ms |
| loopdb — SQL + server | Parser Pratt, planner chọn index, nested loop join, GROUP BY, ràng buộc, giao dịch kiểu PostgreSQL; server giao thức PostgreSQL v3 | 45 test Rust; **JDBC thật 23/23**; **4.803 truy vấn khớp SQLite** |
| loopmq | WAL segment, giao thức nhị phân + CRC, batching, offset consumer; đã sửa 3 lỗi mất dữ liệu (torn tail, restart, fsync) | 16 test, CI Linux/Windows + ASan/UBSan |
| exchange | Matching engine Disruptor, gateway Quarkus, back-office Spring, Aeron, Redpanda | Mã nguồn gốc của dự án Stock_demo |

Chi tiết từng giai đoạn và test list: [ROADMAP.md](ROADMAP.md).

## Chạy thử loopdb

```bash
cd loopdb
cargo test --release                                       # 45 test
cargo run --release --bin loopdb-crashtest -- ./crash 200  # kill cứng 200 lần rồi kiểm tra
cargo run --release --bin loopdb-server -- --data ./ledger.db   # nghe 127.0.0.1:5433
py -3 tools/pgclient.py --port 5433                        # REPL; hoặc psql / JDBC
```

Cần Rust ≥ 1.80. Không cần mạng để build (không có dependency).

## Tài liệu

Mỗi thành phần có tài liệu **luồng chạy** và **kiến thức nền xuống tới hệ điều hành** (syscall, page cache, fsync, torn write, epoll, io_uring): [docs/README.md](docs/README.md).

## Cấu trúc

| Thư mục | Nội dung | Nguồn |
|---|---|---|
| `loopdb/` | Database (Rust) | Viết mới |
| `loopmq/` | Message queue (C++) | `git subtree` từ MessageQueueCplusplus, giữ lịch sử |
| `exchange/` | Sàn giao dịch (Java) | `git subtree` từ Stock_demo, giữ lịch sử |
| `docs/` | Tài liệu thiết kế và kiến thức nền | Viết mới |
