# exchange 01: Outbox: gateway không còn đánh rơi kết quả khớp lệnh

[Mục lục tài liệu](../README.md) · [ledger 02: ngữ nghĩa giao nhận](../ledger/02-delivery-semantics.md) · [ledger 03: chaos](../ledger/03-chaos-testing.md) · [OS 02: page cache và fsync](../os/02-page-cache-and-fsync.md)

Code: [FileOutbox.java](../../exchange/gateway-quarkus/src/main/java/dev/stockexchange/gateway/outbound/FileOutbox.java), [OutboxRelay.java](../../exchange/gateway-quarkus/src/main/java/dev/stockexchange/gateway/outbound/OutboxRelay.java), [AsyncResultPublisher.java](../../exchange/gateway-quarkus/src/main/java/dev/stockexchange/gateway/outbound/AsyncResultPublisher.java). Test: [FileOutboxTest](../../exchange/gateway-quarkus/src/test/java/dev/stockexchange/gateway/outbound/FileOutboxTest.java), [OutboxKafkaIT](../../exchange/gateway-quarkus/src/test/java/dev/stockexchange/gateway/outbound/OutboxKafkaIT.java).

## 1. Vấn đề: ledger chỉ chính xác bằng đầu vào của nó

Chaos test ([ledger 03](../ledger/03-chaos-testing.md)) chứng minh rằng ledger không mất, không trùng **những gì đã vào bus**. Nhưng ai đưa execution vào bus? Gateway của exchange. Trước giai đoạn này, nó làm như sau:

```
request thread ── queue.offer(result) ──► ArrayBlockingQueue (RAM, 65.536 chỗ)
                                               │
                     thread nền ── producer.send(...)   (fire-and-forget, không chờ ACK)
```

Có ba cách làm mất một lệnh khớp, và cả ba đều âm thầm:

| Sự cố | Hậu quả cũ |
|---|---|
| Kafka chậm hoặc chết vài phút, queue đầy | `offer` trả `false`, kết quả bị bỏ, chỉ còn một dòng log lỗi |
| Gateway bị kill / OOM / mất điện | mọi thứ trong queue (tới 65.536 kết quả) biến mất |
| `send` thất bại sau khi hết retry | callback không ai đọc; mất |

Với tiền, "mất âm thầm" là lỗi tệ nhất: lệnh đã khớp trong engine, khách đã thấy "FILLED", nhưng sổ cái không bao giờ ghi.

## 2. Giải pháp: outbox dạng log

**Ý tưởng outbox**: trước khi trả lời, ghi "những gì tôi nợ bus" vào một nơi bền, cùng nhịp với quyết định nghiệp vụ. Một tiến trình khác (relay) chuyển chúng sang bus, và chỉ xóa sau khi bus xác nhận.

Ở các hệ dùng database, outbox thường là một **bảng** được ghi trong **cùng transaction** với dữ liệu nghiệp vụ (pattern "transactional outbox", relay đọc bảng hoặc dùng CDC như Debezium). Engine của exchange không có database: trạng thái nằm trong RAM, kết quả là một sự kiện. Vì vậy outbox ở đây là **một file log append-only** cộng với **một con trỏ (cursor)**:

```
outbox.log   [len u32][crc32 u32][seq u64][topic][key][value]   [len]...   (append-only)
cursor       "1234\n"   = seq đầu tiên mà bus CHƯA xác nhận        (thay atomically)

              cursor                      durableSeq               nextSeq
                │                             │                       │
 ...đã ACK...   ▼  đã fsync, đang/sẽ gửi      ▼  đã write, chưa fsync ▼
```

Đây chính là thiết kế của loopmq/loopdb thu nhỏ: log + CRC + cắt đuôi rách + ghi đè atomically bằng tmp-fsync-rename. Không thêm khái niệm mới nào cho người đọc.

### 2.1 Luồng của một kết quả

```
request thread (Vert.x / REST)                    outbox-relay thread (một thread)
──────────────────────────────                    ─────────────────────────────────
engine trả OrderResult
publish(result):
  append(order-results, clientOrderId, json)
  append(executions, symbol, json) × N
     └─ FileChannel.write → page cache            (~vài µs, không chạm đĩa/mạng)
  unpark(relay) ───────────────────────────────►  runOnce():
trả HTTP 200 cho khách                              sync()          fsync MỘT lần cho mọi append từ lần trước
                                                    pending(500)    chỉ lấy entry đã fsync
                                                    send × n        producer pipeline cả batch
                                                    get() × n       chờ ĐỦ ACK (acks=all)
                                                    markPublished   ghi cursor.tmp, fsync, rename, fsync thư mục
```

Hai quyết định quan trọng:

1. **Request thread không fsync.** fsync tốn 0,1–10 ms (xem [OS 02](../os/02-page-cache-and-fsync.md)). Gọi nó trên mỗi lệnh sẽ biến gateway thành nút cổ chai. Relay fsync một lần cho cả nhóm, giống group commit của loopmq ([loopmq 02](../loopmq/02-event-loop-group-commit.md)).
2. **Relay chỉ gửi entry đã fsync.** Nếu gửi trước khi fsync rồi mất điện, bus có bản ghi mà outbox không còn: không sai (chỉ thừa), nhưng `seq` sau khôi phục bị dùng lại cho bản ghi khác. Quy tắc "fsync trước, gửi sau" giữ cho mọi thứ trên bus luôn có mặt trong outbox.

### 2.2 Cái giá: cửa sổ trước fsync

Kết quả đã `write` nhưng chưa `fsync` nằm trong page cache:

- **kill -9 gateway**: page cache thuộc kernel nên **còn**, lần khởi động sau đọc lại được. Không mất.
- **Mất điện / kernel panic** trong cửa sổ đó (tối đa một vòng relay, cỡ vài ms khi bận, ≤ 50 ms khi rảnh): có thể mất các kết quả cuối.

Muốn đóng cả cửa sổ này thì `publish` phải chờ fsync của relay trước khi trả HTTP (kiểu group commit đồng bộ), đổi lấy độ trễ. Hệ thật thường giải bằng cách khác: **journal của engine** (Aeron Archive / chuỗi lệnh đã sắp thứ tự) là nguồn sự thật, có thể phát lại; outbox là lớp chuyển tải. Exchange này chưa có journal bền (`InMemoryCommandJournal`), nên đây là giới hạn được ghi lại, không giấu.

## 3. Giao nhận: at-least-once, và vì sao vậy là đủ

| Crash lúc | Khi khởi động lại | Kết quả trên bus |
|---|---|---|
| sau `append`, trước `sync` (kill -9) | page cache còn, recovery đọc lại | gửi lần đầu |
| sau `sync`, trước khi gửi | đọc lại từ file | gửi lần đầu |
| sau khi bus ACK, **trước** `markPublished` | cursor chưa dời → gửi lại cả batch | **trùng** |
| sau `markPublished` | cursor đã dời | không gửi lại |

Không thể làm tốt hơn at-least-once chỉ bằng phía gửi: "bus đã ACK" và "cursor đã dời" là hai lần ghi vào hai hệ khác nhau, không có transaction chung. Đây là cùng một bài toán với commit offset trong ledger, chỉ đảo chiều ([ledger 02](../ledger/02-delivery-semantics.md)).

Lời giải nằm ở **đầu nhận**: ledger loại trùng bằng khóa `exec:<executionId>`. Producer Kafka bật `enable.idempotence`, nên trong **một** phiên producer, gửi lại do retry mạng không tạo trùng. Trùng chỉ xuất hiện khi gateway khởi động lại (phiên producer mới), và ledger hấp thụ nó.

**Thứ tự:** relay là một thread, gửi theo thứ tự `seq`, chờ đủ ACK rồi mới gửi batch kế. Kafka giữ thứ tự trong một partition (cùng key `symbol` → cùng partition). Khi gửi lại sau lỗi, bản gốc có thể đã vào bus, nên thứ tự có thể thành `a b a b c d`. **Lần xuất hiện đầu tiên** của mỗi bản ghi vẫn đúng thứ tự, giống lập luận ở [ledger 03 §3](../ledger/03-chaos-testing.md#3-kiểm-tra-gì-ở-cuối).

## 4. Khôi phục và dọn log

Khi mở (`new FileOutbox(dir, …)`):

1. Đọc `cursor` (không có → 0).
2. Quét `outbox.log` từ đầu: mỗi bản ghi kiểm `len` hợp lệ, đủ byte, CRC khớp. Bản ghi đầu tiên hỏng → **dừng**, `truncate` phần sau, fsync. Lý do dừng thay vì nhảy qua: sau một bản ghi rách, ranh giới bản ghi không còn tin được.
3. Bản ghi có `seq ≥ cursor` → nạp lại vào hàng chờ.

Dọn log: khi mọi entry đã được ACK và file > 64 MiB, relay `truncate(0)`. `seq` **không** reset: cursor (đã bền) giữ số tiếp theo, bản ghi mới bắt đầu từ đó. Nhờ vậy không có lúc nào hai bản ghi khác nhau mang cùng `seq`.

**fsync thư mục:** trên Linux, `rename` chỉ bền khi thư mục chứa nó được fsync. Java mở được thư mục bằng `FileChannel` trên Linux/macOS, không được trên Windows (NTFS tự ghi rename vào journal), nên `syncDirectory` là best-effort.

## 5. Khi Kafka chết

Relay nhận lỗi → không dời cursor → backoff 0,1 → 0,2 → … → 5 s → thử lại. Kết quả dồn trong file (64 byte overhead + JSON mỗi bản ghi; 1 triệu kết quả ≈ vài trăm MB), không giới hạn bởi RAM.

Một lỗi tìm ra khi chạy `OutboxKafkaIT`: lần đầu test mất **205 giây**. Khi broker chết, `KafkaProducer.send()` **chặn** tới `max.block.ms` để chờ metadata, rồi trả future đã thất bại. Vòng lặp gửi 100 bản ghi trả giá đó 100 lần. Với giá trị mặc định 60 s, một vòng relay trong lúc mất Kafka sẽ kéo dài **100 phút**. Sửa:

- Sau mỗi `send`, nếu future đã `isDone()` (đã thất bại ngay) → `get()` để ném lỗi, bỏ cả batch.
- `max.block.ms = 5000` thay vì 60.000.

Kết quả: cùng test còn 5 giây. Đây là kiểu lỗi chỉ thấy khi chạy với broker thật và broker chết thật: mock `Sender` trong unit test không bao giờ chặn.

## 6. Kiểm chứng

| Test | Chứng minh |
|---|---|
| `entries_become_visible_only_after_sync` | relay không gửi thứ chưa fsync |
| `unpublished_entries_survive_a_restart…` | mở lại: chỉ entry chưa ACK quay lại; `seq` tiếp tục, không dùng lại |
| `torn_tail_is_cut…` | cắt 5 byte cuối (mô phỏng ghi dở): giữ 2 bản đầu, cắt đuôi, append tiếp được |
| `a_corrupt_record_stops_recovery_there` | lật 1 bit trong bản ghi 2: CRC sai, chỉ giữ bản 1 |
| `log_is_compacted_once_everything_is_published` | truncate khi hết pending; số thứ tự vẫn liên tục sau khi mở lại |
| `relay_moves_the_cursor_only_after_the_bus_acknowledged` | bus lỗi giữa batch: cursor đứng yên; lần sau gửi lại, bus thấy `a b a b c d` |
| `relay_sends_in_batches_in_order` | batch 3/3/1, đúng thứ tự |
| `OutboxKafkaIT` (Redpanda thật) | 300 kết quả sinh ra khi broker không tới được → 2 vòng relay thất bại, cursor = 0 → "khởi động lại" (mở outbox mới từ đĩa) với broker sống → 300/300 bản ghi trên topic, đúng thứ tự |

Mutation (đều làm test đỏ):

- relay dời cursor **trước** khi gửi → `relay_moves_the_cursor_only_after…` đỏ;
- `pending()` bỏ điều kiện "đã fsync" → `entries_become_visible_only_after_sync` đỏ.

```bash
cd exchange
mvn -pl gateway-quarkus -am test -Dtest=FileOutboxTest -Dsurefire.failIfNoSpecifiedTests=false
LEDGERLINE_KAFKA_BOOTSTRAP=127.0.0.1:19092 mvn -pl gateway-quarkus -am test \
    -Dtest=OutboxKafkaIT -Dsurefire.failIfNoSpecifiedTests=false
```

CI chạy cả hai trong job `ledger` (đã có Redpanda).

Phụ: khi đưa test gateway vào CI, `OrderResourceTest` (có sẵn từ khi import exchange) đỏ vì SmallRye Config coi `gateway.auth.jwt-public-key=""` là **thiếu** giá trị và không inject được vào `String`. Sửa bằng `Optional<String>`. Bài học: một module chưa từng chạy trong CI thì coi như chưa có test.

## 7. So sánh với các lựa chọn khác

| Cách | Mất khi crash | Độ trễ request | Phụ thuộc | Ghi chú |
|---|---|---|---|---|
| Queue RAM + fire-and-forget (cũ) | có, tới cả queue | thấp nhất | — | mất âm thầm |
| `send().get()` đồng bộ trên request thread | không | + 1 RTT Kafka (ms) | Kafka phải sống thì mới nhận lệnh | Kafka chết = sàn ngừng |
| Transactional outbox (bảng DB) + CDC | không | + 1 transaction DB | DB, Debezium | chuẩn khi đã có DB |
| **Outbox file + relay (ở đây)** | không với kill -9; cửa sổ ≤ 1 vòng relay khi mất điện | + 1 `write()` (µs) | đĩa local | at-least-once, consumer phải idempotent |
| Journal engine (Aeron Archive) làm nguồn, bridge đọc journal | không | đã trả trong journal | Aeron | đích đến dài hạn; outbox file là bước tạm có thể thay |

## 8. Chạy thật: exchange → outbox → Redpanda → ledger → loopdb

[scripts/demo-live.sh](../../scripts/demo-live.sh) dựng toàn bộ chuỗi bằng **binary thật** (gateway Quarkus đã đóng gói, `Main settle`, `loopdb-server`) và đặt lệnh qua REST:

```
1. fund tài khoản 1–4 trong loopdb (idempotent: chạy lại không nạp thêm)
2. gateway #1, Kafka KHÔNG tới được (127.0.0.1:1)
     20 cặp lệnh bán/mua → 20 execution; kết quả dồn trong outbox (20 KB)
3. kill -9 gateway #1
4. worker ledger (Kafka thật, topic riêng cho lần chạy)
5. gateway #2 trên CÙNG thư mục outbox, Kafka sống
     "Outbox recovered 60 unpublished results" = 40 order result (20 bán + 20 mua) + 20 execution
     thêm 20 cặp lệnh → tổng 40 execution
6. chờ ledger: TRADE + REJECTED = 40, bất biến đúng → OK, ngược lại exit 1
```

Kết quả (laptop Windows, Redpanda trong Docker):

```
account             USD       ACME
1              10006172        940
2               9993828       1060
3              10006192        940
4               9993808       1060
journal: TRADE=40 REJECTED=0
invariants: OK
OK: 40 executions from two gateway lifetimes (one killed while Kafka was down)
    are in the ledger exactly once; invariants hold.
```

CI chạy script này trong job `ledger`. Lần chạy thật đầu tiên tìm ra **hai lỗi có sẵn** mà mọi unit test đều không thấy.

### 8.1 Cầu nối Kafka của exchange chưa từng hoạt động ở profile prod

Relay thất bại mãi với `ClassNotFoundException: net.jpountz.lz4.LZ4Factory`. Gateway đặt `compression.type=lz4`, `kafka-clients` khai báo `org.lz4:lz4-java` là dependency runtime, nhưng **Quarkus BOM 3.27 loại nó ra** (bản 1.8.0 có CVE) và thay bằng fork `at.yawk.lz4:lz4-java`. Bản fork chỉ được thêm tự động khi dùng extension `quarkus-kafka-client`, mà gateway lại gọi thẳng `kafka-clients`.

Hệ quả với code cũ (fire-and-forget): **mọi** `send` thất bại, và chỉ để lại một dòng log `Unable to publish trading result`. Ở profile prod, chưa có kết quả nào tới được Kafka. Với outbox, lỗi này lộ ra ngay: kết quả nằm chờ, không mất, và log nói rõ nguyên nhân.

Ba lớp sửa:

1. Thêm `at.yawk.lz4:lz4-java` (version do BOM quản lý) vào `gateway-quarkus/pom.xml`.
2. `OutboxRelay` giữ `lastError()`, và gateway in **nguyên nhân gốc** trong log cảnh báo. Bản đầu của relay nuốt exception, nên dòng "Kafka did not acknowledge" không nói được gì.
3. `OutboxKafkaIT` dùng **chính** `AsyncResultPublisher.producerProperties(...)` thay vì tự dựng producer. IT cũ có producer riêng, không nén, nên xanh dù production hỏng. Đã kiểm chứng: gỡ dependency lz4 thì IT đỏ; trả lại thì xanh.

Bài học: test tích hợp phải dùng **cấu hình production**, không phải một bản "tương tự" viết riêng cho test.

### 8.2 Engine khởi động lại thì ledger bỏ giao dịch thật

`DeterministicMatchingEngine` giữ trạng thái trong RAM và đếm `executionId` từ 1. Ledger loại trùng theo khóa `exec:<executionId>`. Sau khi gateway khởi động lại, execution mới mang id 1, 2, 3… trùng với id của giao dịch **khác** đã settle, nên ledger trả `DUPLICATE` và **bỏ giao dịch thật**. Idempotency key chỉ đúng khi khóa là duy nhất **vĩnh viễn**, không chỉ trong một đời process.

Sửa: engine nhận `executionIdBase`. Gateway truyền `thời điểm khởi động (ms) × 1.000.000`: hai lần khởi động cách nhau ≥ 1 ms không bao giờ đụng nhau, trừ khi lần trước phát quá 1 triệu execution cho mỗi ms chênh lệch (≈ 1 tỷ/giây), và không tràn `long` tới năm 2262. Constructor mặc định vẫn bắt đầu từ 1, để test và replay journal giữ được tính tất định: base là một phần trạng thái của engine, replay phải dùng cùng base. Khi engine có journal bền, base nên lấy từ id cuối cùng trong journal thay vì đồng hồ.

Trong demo, hai đời gateway sinh 40 id khác nhau và ledger có đủ 40 dòng TRADE. Nếu không sửa, đời thứ hai sẽ phát lại id 1–20 và 20 giao dịch sẽ thành `DUPLICATE`. Điều này **suy ra từ code** và được kiểm bằng unit test `executionIdsStartAfterTheGivenBase…`; demo chưa được chạy với bản engine cũ.

## Câu hỏi tự kiểm tra

1. Vì sao request thread chỉ `write()` mà không `fsync()`? Cửa sổ rủi ro chính xác là gì, và nó khác nhau thế nào giữa kill -9 và mất điện?
2. Nếu relay gửi entry **chưa** fsync, rồi mất điện, điều gì xảy ra với `seq`? Vì sao đó là vấn đề dù bus chỉ "thừa" bản ghi?
3. Vì sao không thể đạt exactly-once chỉ bằng phía gửi? Ai chịu trách nhiệm loại trùng trong Ledgerline?
4. Vì sao recovery dừng ở bản ghi hỏng đầu tiên thay vì bỏ qua nó và đọc tiếp?
5. Khi truncate log về 0, điều gì đảm bảo `seq` không bị dùng lại?
6. Giải thích lỗi 205 giây. Vì sao unit test với `Sender` giả không thể bắt được nó?
7. Vì sao lỗi thiếu lz4 tồn tại lâu mà không ai thấy với code fire-and-forget, nhưng lộ ra ngay với outbox?
8. Idempotency key `exec:<executionId>` cần tính chất gì của `executionId`? Kể một cách khác (ngoài thời điểm khởi động) để đảm bảo tính chất đó.
