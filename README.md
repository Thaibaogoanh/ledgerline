# Ledgerline

**Một sàn giao dịch chứng khoán chạy trên database và message queue tự viết từ đầu.**

Sàn khớp lệnh bằng Java (LMAX Disruptor). Sự kiện khớp lệnh đi qua **loopmq**, một message queue kiểu Kafka viết bằng C++. Sổ cái kép (double-entry ledger) của back-office nằm trên **loopdb**, một database quan hệ viết bằng Rust, không phụ thuộc thư viện nào, có WAL, khôi phục sau crash, giao dịch serializable, SQL (join, aggregate, index phụ), và nói giao thức PostgreSQL nên driver JDBC chính thức dùng được.

Mục tiêu kỹ thuật cuối cùng: **giết database hoặc message queue giữa lúc đang giao dịch, và sổ cái vẫn cân, không mất lệnh nào.**

## Kiến trúc

```
 Client ──► Gateway (Quarkus) ──► Matching engine (Java, Disruptor)       exchange/
                                         │ sự kiện khớp lệnh
                                         ▼
                         loopmq (C++)  hoặc  Redpanda                      loopmq/
                                         │
                                         ▼
      Settlement worker + sổ cái kép (cổng EventBus: loopmq | Redpanda)   ledger/
                                         │ JDBC (giao thức PostgreSQL)
                                         ▼
                                 loopdb (Rust)                             loopdb/
```

## Trạng thái

| Thành phần | Đã có | Bằng chứng |
|---|---|---|
| loopdb — storage | Trang 8 KiB + CRC, WAL ảnh trang + khôi phục, snapshot (single writer, copy-on-write), checkpoint, cache CLOCK, B+tree zero-copy | **200 lần kill cứng, 35.334 giao dịch đã ACK, 0 mất, 0 dở dang**; khôi phục p50 30 ms |
| loopdb — SQL + server | Parser Pratt, planner chọn index, nested loop join, GROUP BY, ràng buộc, giao dịch kiểu PostgreSQL; server giao thức PostgreSQL v3 | 45 test Rust; **JDBC thật 23/23**; **4.803 truy vấn khớp SQLite** |
| loopmq | WAL segment, giao thức nhị phân + CRC, offset consumer bền (ghi nguyên tử), OffsetFetch, an toàn nhiều producer, chương trình `loopmq-broker`; đã sửa 5 lỗi (torn tail, restart, fsync, data race, offset file) | 19 test, CI Linux/Windows + ASan/UBSan; **kill -9 broker: 0 bản ghi ACK mất** |
| ledger | Sổ cái kép qua JDBC (chạy cả loopdb và PostgreSQL), cổng `EventBus` 3 adapter (loopmq tự viết client, Kafka/Redpanda, in-memory), settlement worker effectively-once | 44 test trên máy dev (+23 Kafka/PostgreSQL ở CI); **kill -9 loopdb giữa 300 lần ghi: đủ 300, không trùng**; crash giữa DB và offset commit: giao lại, áp dụng 1 lần |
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

## Chạy thử sổ cái trên stack tự viết

```bash
(cd loopdb && cargo build --release --bin loopdb-server)
(cd loopmq && cmake -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build --target loopmq-broker)
cd ledger && mvn test                                       # 44 test; Kafka/PostgreSQL khi có biến môi trường
```

Demo `simulate` (nạp tiền, publish 2.000 lệnh khớp, settle, kiểm bất biến): [ledger 01 §8](docs/ledger/01-overview-and-flows.md#8-chạy).

## Tài liệu

Mỗi thành phần có tài liệu **luồng chạy** và **kiến thức nền xuống tới hệ điều hành** (syscall, page cache, fsync, torn write, epoll, io_uring): [docs/README.md](docs/README.md).

## Cấu trúc

| Thư mục | Nội dung | Nguồn |
|---|---|---|
| `loopdb/` | Database (Rust) | Viết mới |
| `loopmq/` | Message queue (C++) | `git subtree` từ MessageQueueCplusplus, giữ lịch sử |
| `ledger/` | Sổ cái kép, cổng EventBus, settlement worker (Java) | Viết mới |
| `exchange/` | Sàn giao dịch (Java) | `git subtree` từ Stock_demo, giữ lịch sử |
| `docs/` | Tài liệu thiết kế và kiến thức nền | Viết mới |
