# ledger 02: Ngữ nghĩa giao nhận: at-most-once, at-least-once, "effectively once"

[Mục lục tài liệu](../README.md) · [ledger 01: Tổng quan và luồng](01-overview-and-flows.md)

Câu hỏi phỏng vấn hay gặp nhất về message queue là: "Làm sao xử lý mỗi message đúng một lần?" Câu trả lời trung thực: **không làm được chỉ bằng message queue** khi hiệu ứng nằm ở một hệ thống khác. Phải kết hợp giao **ít nhất một lần** với xử lý **idempotent**. Tài liệu này chứng minh điều đó bằng cách đi qua từng điểm crash của worker.

## 1. Ba điểm có thể chết

```
       poll()            ghi DB + COMMIT            commitOffset()
  ───────●───────────────────────●──────────────────────────●──────────►
         A                       B                          C
```

Hai thứ phải bền là **hiệu ứng** (dòng trong sổ cái) và **vị trí** (offset của group). Chúng nằm ở hai hệ thống khác nhau, và không có giao dịch nào bao trùm cả hai.

### Thứ tự đúng: DB trước, offset sau (cách của worker)

| Chết ở | Trạng thái bền | Sau khi khởi động lại | Kết quả |
|---|---|---|---|
| trước B | không có gì | đọc lại từ offset cũ, xử lý | đúng |
| giữa B và C | DB **có**, offset **chưa** | đọc lại batch, mỗi bản ghi gặp cổng idempotency → `DUPLICATE` | đúng, giao lại nhưng chỉ áp dụng một lần |
| sau C | cả hai | đọc tiếp | đúng |

### Thứ tự sai: offset trước, DB sau

| Chết ở | Trạng thái bền | Kết quả |
|---|---|---|
| giữa commitOffset và COMMIT DB | offset **có**, DB **chưa** | **mất settlement**: group đã nhảy qua, không ai xử lý lại |

Đó là at-most-once. Với log click chuột thì chấp nhận được. Với tiền thì không.

Test `crash_after_db_commit_before_offset_commit_redelivers_but_applies_once` giả lập chết đúng giữa B và C: hook ném lỗi sau khi DB commit batch thứ 3 (offset 40..59). Worker mới bắt đầu ở offset 40, nhận lại 20 bản ghi, ghi nhận 20 `DUPLICATE`, rồi xử lý tiếp 40 bản ghi mới. Số dư khớp đúng mô hình.

## 2. "Exactly-once" của Kafka che phủ tới đâu

Kafka có hai cơ chế thường bị gọi chung là exactly-once:

1. **Producer idempotent** (`enable.idempotence=true`, mà `KafkaEventBus` bật). Mỗi producer có một producer id, mỗi bản ghi có số thứ tự theo partition. Nếu ACK bị mất và producer gửi lại, broker nhận ra số thứ tự trùng và bỏ bản sao. Cơ chế này chống trùng **trên log**, không liên quan gì tới DB của consumer.
2. **Transactions** (`transactional.id`, `sendOffsetsToTransaction`, `isolation.level=read_committed`). Các bản ghi ghi ra topic khác và offset của consumer được commit **nguyên tử cùng nhau**. Chuỗi read-process-write **từ Kafka tới Kafka** có thể đạt exactly-once theo cách này.

Hiệu ứng của worker nằm trong **loopdb**, ngoài Kafka, nên cơ chế (2) không giúp được. Muốn nguyên tử thật có hai cách:

- **Idempotency trong DB đích** (cách đang làm): khóa sự kiện là khóa chính, ghi trong cùng giao dịch với hiệu ứng.
- **Lưu offset trong chính DB đích**: ghi `(group, topic, partition, offset)` vào một bảng trong cùng giao dịch với bút toán; khi khởi động thì `seek()` tới offset đọc từ DB. Khi đó offset của broker chỉ còn là thông tin tham khảo. Cách này loại bỏ được giao lại, nhưng mỗi consumer phải tự quản lý vị trí của mình.

Ở đây chọn cách thứ nhất, vì nó đồng thời chống được trùng **từ phía producer**. Gateway hoặc engine gửi lại cùng một execution (retry, failover) thì cùng `executionId`, cùng khóa, và vẫn chỉ áp dụng một lần. Test `trades_duplicates_and_poison...` publish lại 10 execution đã có, kết quả là 10 `DUPLICATE`.

Thuật ngữ trung thực cho cả hệ là **effectively once**: giao có thể nhiều lần, áp dụng đúng một lần.

## 3. Idempotency key phải đến từ đâu

Khóa phải **đi theo sự kiện** chứ không theo lần giao: `executionId` do matching engine cấp, không phải offset. Nếu dùng offset làm khóa:

- Cùng execution được publish hai lần sẽ có hai offset, thành hai khóa và bị áp dụng hai lần.
- Đổi broker (Redpanda sang loopmq) hoặc replay sang topic khác thì offset đổi, khóa đổi theo.

Ngoại lệ là `POISON`. Bản ghi hỏng không có `executionId` đọc được, nên vị trí của nó là thứ duy nhất định danh được nó.

## 4. Commit offset của loopmq bền tới đâu

Hai thao tác của broker có ngữ nghĩa bền riêng:

| Thao tác | Bền khi trả lời OK | Cơ chế |
|---|---|---|
| Produce | segment đã `fsync` (chính sách `every`) | `Segment::Append` → `write` + `fsync` |
| CommitOffset | file offset mới đã `fsync` và đã `rename` vào chỗ file cũ | `StateStore::FlushToDisk`, xem [loopmq 01 §3](../loopmq/01-integration-changes.md#3-offset-bền-ghi-file-tạm-fsync-rename) |

Test `kill_9_broker_keeps_acknowledged_records_and_committed_offsets` kiểm tra: publish 20 bản ghi, commit 15, `TerminateProcess` broker, khởi động lại. Kết quả: offset đã commit vẫn là 15, Fetch trả 15..19, publish tiếp nhận offset 20.

Trước giai đoạn 3, `StateStore` mở file với `O_TRUNC` rồi ghi đè ngay tại chỗ. Crash giữa lúc truncate và lúc ghi để lại một file **rỗng**: mọi group quên vị trí và đọc lại topic từ offset 0. Với sổ cái idempotent, hậu quả "chỉ" là xử lý lại toàn bộ lịch sử. Với consumer không idempotent, đó là xử lý trùng hàng loạt.

## 5. Bảng so sánh

| | At-most-once | At-least-once | Effectively once (ở đây) | Exactly-once Kafka transactions |
|---|---|---|---|---|
| Thứ tự | offset → hiệu ứng | hiệu ứng → offset | hiệu ứng → offset | nguyên tử cả hai |
| Crash giữa chừng | mất | trùng | trùng khi giao, không trùng khi áp dụng | không |
| Cần ở đích | không | không | khóa idempotency trong cùng giao dịch | đích cũng là Kafka |
| Chống producer gửi trùng | không | không | **có** (khóa = id sự kiện) | có (idempotent producer) |

## Câu hỏi tự kiểm tra

1. Vẽ lại bảng ở mục 1 cho thứ tự sai. Điểm crash nào gây mất dữ liệu?
2. Vì sao `enable.idempotence=true` ở producer không thay được cổng idempotency trong sổ cái?
3. Nếu lưu offset trong loopdb cùng giao dịch với bút toán, còn cần `CommitOffset` của broker để làm gì?
4. Vì sao khóa idempotency không được là offset?
5. Broker ghi offset bằng `O_TRUNC` rồi `write`. Kể chính xác chuỗi sự kiện dẫn tới file rỗng sau khi mất điện.
