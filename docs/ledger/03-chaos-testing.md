# ledger 03: Chaos test: kill -9 database, broker và worker trong lúc settle

[Mục lục tài liệu](../README.md) · [ledger 01](01-overview-and-flows.md) · [ledger 02: ngữ nghĩa giao nhận](02-delivery-semantics.md) · [OS 04: kill và process](../os/04-processes-threads-memory.md)

Các test ở giai đoạn 3 mỗi lần làm hỏng **một** chỗ, ở **một** thời điểm do test chọn. Production không lịch sự như vậy: database khởi động lại giữa một batch, broker chết khi producer đang chờ ACK, pod của worker bị OOM-kill giữa hai lần commit. Giai đoạn 5 thả cả ba thứ đó cùng lúc, ngẫu nhiên, và đòi sổ cái phải **chính xác tới từng đơn vị**.

Code: [ChaosTest.java](../../ledger/src/test/java/dev/ledgerline/settlement/ChaosTest.java), [SettlementWorker.runResilient](../../ledger/src/main/java/dev/ledgerline/settlement/SettlementWorker.java).

## 1. Dựng cảnh

```
 producer (thread trong test)                       chaos monkey (thread trong test)
   sinh lệnh khớp, publish, thử lại tới khi có ACK      mỗi 0,2–1,2 s chọn 1 trong 3 nạn nhân:
        │                                                 kill -9, nằm im 0–300 ms, khởi động lại
        ▼                                                 trên CÙNG dữ liệu, CÙNG cổng
   loopmq-broker  (process)  ◄────────────────────────────┤
        │                                                 │
        ▼                                                 │
   Main settle    (process JVM riêng) ◄───────────────────┤
        │ JDBC                                            │
        ▼                                                 │
   loopdb-server  (process)  ◄────────────────────────────┘
```

- **kill -9** = `SIGKILL` trên Linux, `TerminateProcess` trên Windows. Không destructor, không flush, không shutdown hook. Với process, đó giống hệt mất điện. Với dữ liệu thì không hẳn, xem §6.
- Trước khi bắt đầu: 12 tài khoản, mỗi tài khoản 600.000 USD và 120 ACME.
- Trong 20 giây: khoảng 4.200–4.400 lệnh khớp, mỗi process bị giết 5–8 lần.
- Lịch kill có seed (`LEDGERLINE_CHAOS_SEED`): cùng seed thì cùng chuỗi nạn nhân và khoảng nghỉ, nên một lịch làm test đỏ có thể chạy lại. Thời điểm chính xác so với từng batch vẫn khác nhau giữa các lần (lập lịch của OS).

## 2. Mỗi kiểu kill thử thách điều gì

| Ai chết | Lúc đó đang có gì | Cơ chế phải cứu | Code |
|---|---|---|---|
| **loopdb** | Một transaction `applyAll` đang dở, hoặc COMMIT đã gửi mà chưa nhận trả lời | Giao dịch dở bị WAL bỏ qua khi khôi phục (chưa có commit record). pgjdbc báo `08006`; `Ledger.inTx` kết nối lại và chạy lại **cả** batch. Nếu COMMIT thật ra đã bền (**commit mơ hồ**), lần chạy lại gặp cổng idempotency và mọi lệnh trả `DUPLICATE` | [loopdb 03](../loopdb/03-wal-and-recovery.md), `Ledger.inTx` |
| **loopmq** | Producer đang chờ ACK; worker đang poll hoặc commit offset | Producer không có ACK nên gửi lại **cùng** bản ghi. Nếu broker đã ghi nó trước khi chết, log có bản trùng. Worker mất kết nối (`BusException`) → `runResilient` subscribe lại từ offset đã commit | [loopmq 02](../loopmq/02-event-loop-group-commit.md), `runResilient` |
| **worker** | Batch đã vào DB nhưng chưa commit offset, hoặc ngược lại | Worker mới đọc lại từ offset **đã commit**. Batch đã vào DB được giao lại và bị chặn ở cổng idempotency. Batch chưa vào DB thì được áp dụng lần đầu | [ledger 02](02-delivery-semantics.md) |

**Commit mơ hồ** là chỗ hay bị hỏi nhất: client gửi COMMIT, kết nối đứt, client **không thể biết** giao dịch đã commit hay chưa. Có hai cách thoát:

1. Hỏi lại database bằng một khóa mà giao dịch đã ghi (ở đây là `event_id` trong `ledger_journal`).
2. Thiết kế sao cho **chạy lại là an toàn**: lần chạy lại hoặc tạo kết quả lần đầu, hoặc trả `DUPLICATE`.

Sổ cái làm cách 2. Đó là lý do idempotency key không phải "tính năng thêm" mà là điều kiện để có thể retry.

## 3. Kiểm tra gì ở cuối

1. **Không mất, không trùng:** số dòng journal loại `TRADE` + `REJECTED` = đúng số lệnh đã sinh. `event_id` là khóa chính của journal nên không thể có hai dòng cho một lệnh. Bằng nhau nghĩa là không thiếu lệnh nào.
2. **Đúng từng đồng:** mỗi số dư bằng một **mô hình** trong bộ nhớ, áp dụng các lệnh **một lần**, **theo thứ tự sinh**, với cùng luật: đủ tiền mới áp dụng, không thì từ chối.
3. **Bất biến của sổ cái** (`checkInvariants`): tổng mỗi tài sản bằng 0; số dư cache bằng `SUM(postings)`; không tài khoản khách nào âm; không posting mồ côi.

Vì sao điểm 2 đúng được dù có trùng và retry: producer chỉ chuyển sang lệnh `k+1` sau khi `k` có ACK. Vậy **lần xuất hiện đầu tiên** của mỗi lệnh trong log theo đúng thứ tự sinh. Các bản trùng (do gửi lại) chỉ nằm sau bản gốc và bị cổng idempotency bỏ qua. Thứ tự áp dụng khớp mô hình, nên quyết định "từ chối vì thiếu tiền" cũng khớp.

## 4. Bài học: phiên bản đầu của test quá yếu

Phiên bản đầu chạy worker là một **thread trong test** và chỉ kill hai server. Nó xanh. Rồi một mutation test được thử: đổi thứ tự trong `runOnce` thành **commit offset trước, ghi DB sau** (đây là at-most-once, sai về nguyên tắc cho tiền). **Test vẫn xanh.**

Lý do: worker không bao giờ chết. DB chết thì `Ledger` tự thử lại cho tới khi DB sống lại, nên batch luôn được ghi. Batch chỉ mất khi **chính worker** chết đúng **giữa** hai lần commit, mà test không bao giờ tạo ra tình huống đó.

Sửa: worker chạy là **một process riêng** (`Main settle`, đúng entry point của production), và chaos monkey giết cả nó. Với cùng mutation:

```
expected: <4388> but was: <4179>      ← 209 lệnh khớp biến mất khỏi sổ cái
```

Với code đúng: xanh 5/5 lần (seed 11) và với seed 1, 2.

Bài học tổng quát: **một test chịu lỗi chỉ đáng tin khi đã thấy nó đỏ** với đúng lỗi mà nó tuyên bố bắt được. Đó là lý do mỗi giai đoạn đều có mục mutation trong [ROADMAP](../../ROADMAP.md).

## 5. Số liệu mỗi lần chạy

| Seed | Lệnh khớp | kill loopdb | kill loopmq | kill worker | Producer gửi lại | Kết quả |
|---|---|---|---|---|---|---|
| 11 (×5 lần) | 4.245–4.336 | 7 | 5 | 6 | 24–26 | xanh |
| 1 | 4.330 | 8 | 6 | 5 | 25 | xanh |
| 2 | 4.142 | 6 | 8 | 6 | 34 | xanh |
| 11, mutation "offset trước" | 4.388 | 7 | 5 | 6 | 25 | **đỏ: thiếu 209** |

Laptop Windows, 20 giây mỗi lần. Dòng `stats` của worker chỉ tính từ lần khởi động gần nhất (process bị giết thì bộ đếm mất), ví dụ `duplicates=50`: worker vừa khởi động lại, nhận lại đúng một batch 50 bản ghi đã nằm trong DB.

## 6. Giới hạn: kill -9 chưa phải mất điện

| | kill -9 process | Mất điện / kernel panic |
|---|---|---|
| Page cache của OS | **còn** (thuộc kernel, không thuộc process) | **mất** mọi trang chưa fsync |
| `write()` chưa fsync | vẫn đọc được sau khi khởi động lại | có thể mất, hoặc chỉ còn một phần (torn write) |
| Thứ tự ghi xuống đĩa | không liên quan | đĩa và FS có thể đổi thứ tự nếu không có barrier |

Vì vậy chaos test này chứng minh **logic khôi phục và giao thức** (retry, idempotency, thứ tự commit, khôi phục WAL), nhưng **không** chứng minh fsync được gọi đúng chỗ. Phần đó có ba lớp khác bảo vệ:

- Test đếm fsync và test torn tail ([loopdb 06](../loopdb/06-testing.md), test `segment_fsync_policy`).
- Crash harness của loopdb (200 lần kill, kiểm tra từng giao dịch đã ACK).
- Watermark bền của loopmq: consumer không đọc bản chưa fsync ([loopmq 02 §3](../loopmq/02-event-loop-group-commit.md#3-watermark-bền-consumer-không-đọc-thứ-chưa-chắc-chắn)).

Muốn kiểm chứng thật sự thì cần mất điện mô phỏng. loopdb đã có: [loopdb 09](../loopdb/09-power-loss.md) ghi lại mọi thao tác I/O rồi dựng lại 1.115 trạng thái đĩa sau khi cắt điện; xoá fsync của commit hoặc của checkpoint thì test đỏ, điều mà chaos test này không làm được. loopmq và outbox của gateway chưa có test tương đương.

## 7. Chạy

```bash
cd ledger
mvn test -Dtest=ChaosTest                                    # 20 s, seed 11
LEDGERLINE_CHAOS_SECONDS=120 LEDGERLINE_CHAOS_SEED=5 mvn test -Dtest=ChaosTest
```

Cần `loopdb-server` và `loopmq-broker` đã build (xem [README](../../README.md)). CI chạy test này trong job `ledger` trên Linux.

## Câu hỏi tự kiểm tra

1. Vì sao kill database **không** bao giờ làm mất batch, kể cả khi worker commit offset trước?
2. Commit mơ hồ là gì? Kể hai cách xử lý, và vì sao sổ cái chọn cách "chạy lại an toàn".
3. Chứng minh rằng thứ tự áp dụng trong ledger khớp thứ tự sinh lệnh, dù producer gửi lại và log có bản trùng.
4. Một test chịu lỗi xanh 100 lần. Bạn cần thêm gì trước khi tin nó?
5. Chaos test này không bắt được lỗi nào mà một bài test mất điện thật sẽ bắt được? Cho ví dụ cụ thể.
