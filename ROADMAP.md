# Lộ trình, trạng thái và test list

[README](README.md) · [Tài liệu](docs/README.md)

Ký hiệu: ✅ xong (có bằng chứng) · 🟡 đang làm · ⬜ chưa làm.

## Giai đoạn

| # | Giai đoạn | Trạng thái | Bằng chứng khi xong |
|---|---|---|---|
| 0 | Dựng monorepo, nhập `exchange/` và `loopmq/` giữ lịch sử | ✅ 2026-12-02 | `git log -- exchange/ loopmq/` |
| 1 | loopdb storage engine: trang, WAL, khôi phục, snapshot, B+tree | ✅ 2026-12-02 | 15 test xanh; crash harness 200 lần kill, 0 vi phạm |
| 2 | loopdb SQL: catalog, kiểu dữ liệu, parser, executor, giao thức PostgreSQL (psql + JDBC) | ⬜ | `psql` và JDBC chạy được; differential test với SQLite |
| 3 | Nối vào sàn: back-office ghi sổ cái vào loopdb; cổng `EventBus` chạy cả Redpanda và loopmq | ⬜ | Cùng bộ test chạy xanh trên hai profile |
| 4 | Nâng loopmq: fsync theo batch, event loop epoll, Java client | ⬜ | Benchmark trước/sau; so với Redpanda |
| 5 | Chứng minh: chaos (kill DB/MQ giữa giao dịch), benchmark, dashboard, design doc, video demo | ⬜ | Bảng số liệu + sổ cái cân sau mọi lần kill |
| + | (Tùy chọn) Trợ lý AI cho trader qua AgentGuard | ⬜ | Demo chặn PII, citation giả |

## Test list

### loopdb — giai đoạn 1 ✅

- [x] CRC-32 đúng vector chuẩn; lật 1 bit trong trang → `Corrupt`
- [x] CLOCK giữ trang nóng qua một lần quét lớn; trang bị loại vẫn đọc được khi đang giữ `Arc`
- [x] B+tree khớp `BTreeMap`: 6 seed × 25 lần mở lại, rollback, checkpoint, cache 16 trang
- [x] 200.000 key → cây ≤ 3 tầng; cell quá lớn → `TooLarge`
- [x] Cắt WAL ở 60 vị trí ngẫu nhiên → đúng commit đầy đủ cuối cùng
- [x] Lật 1 byte giữa commit thứ 20 → còn đúng 19 commit
- [x] Mutation: nhận frame chưa commit → test khôi phục đỏ
- [x] Snapshot: reader cũ không thấy commit mới; không bao giờ đọc nửa giao dịch (4 reader, 300 commit)
- [x] Checkpoint tôn trọng reader cũ; reset WAL khi reader đóng
- [x] Single writer: writer thứ hai hết hạn chờ → `Busy`
- [x] Crash harness: 200 lần kill cứng, 35.334 giao dịch đã ACK, 0 mất, 0 dở dang
- [ ] Mất điện thật trong VM (giai đoạn 5)

### loopdb — giai đoạn 2 ⬜

- [ ] Catalog: CREATE TABLE / INDEX bền qua restart, ROLLBACK DDL không để lại bảng
- [ ] Mã hóa key giữ thứ tự (memcomparable) cho số nguyên âm/dương, text, NULL
- [ ] Parser: bảng ưu tiên toán tử, logic ba giá trị của NULL, fuzz không panic
- [ ] Executor: differential test với SQLite trên truy vấn sinh ngẫu nhiên
- [ ] Giao thức: `psql` chạy DDL/DML/transaction; JDBC `PreparedStatement`; ngắt client không để giao dịch treo

### loopmq — đã làm trước giai đoạn 0 ✅

- [x] Torn tail được cắt khi khôi phục (test hồi quy)
- [x] Khởi động lại nạp mọi segment, không cấp trùng offset (test hồi quy)
- [x] Retention xong rồi khởi động lại vẫn tiếp tục offset (test hồi quy)
- [x] FsyncPolicy: đếm đúng số lần fsync; số đo ~20.600 / ~19.100 / ~1.500 lần ghi mỗi giây

## Nhật ký

| Ngày | Việc |
|---|---|
| 2026-12-02 | Tạo monorepo; nhập exchange và loopmq bằng `git subtree` |
| 2026-12-02 | loopdb giai đoạn 1: code, 15 test, crash harness, 6 tài liệu loopdb và 4 tài liệu OS |
