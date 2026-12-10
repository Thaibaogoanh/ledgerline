# ledger 01: Sổ cái kép, cổng EventBus và luồng settlement

[Mục lục tài liệu](../README.md) · [ledger 02: Ngữ nghĩa giao nhận](02-delivery-semantics.md) · [loopmq: thay đổi giai đoạn 3](../loopmq/01-integration-changes.md)

Giai đoạn 3 nối ba phần tự viết thành một đường đi có tiền thật chạy qua. Sự kiện khớp lệnh nằm trên một log (loopmq hoặc Redpanda). Worker đọc log, ghi bút toán kép vào loopdb qua JDBC, rồi mới báo cho log biết mình đã đọc tới đâu.

Module: [`ledger/`](../../ledger/) (Java 21, Maven). Phụ thuộc: driver JDBC chính thức của PostgreSQL và `kafka-clients`. Client loopmq tự viết, không thư viện.

## 1. Bản đồ mã nguồn

| File | Vai trò |
|---|---|
| `bus/EventBus.java`, `BusConsumer.java`, `BusRecord.java` | **Cổng** (port): publish, subscribe theo group, poll, commit offset |
| `bus/InMemoryEventBus.java` | Bản tham chiếu: một list mỗi topic, một khóa |
| `bus/loopmq/LoopMqClient.java` | Client nhị phân cho giao thức loopmq: framing, little-endian, CRC-32 |
| `bus/loopmq/LoopMqEventBus.java` | Adapter loopmq; poll lặp lại với sleep tăng dần (loopmq chưa có long-poll) |
| `bus/kafka/KafkaEventBus.java` | Adapter Kafka/Redpanda: `acks=all`, producer idempotent, `assign()` + commit tay |
| `bus/EventBuses.java` | Chọn adapter từ một chuỗi: `inmemory:`, `loopmq://h:p`, `kafka://h:p` |
| `ledger/Execution.java`, `ExecutionCodec.java` | Sự kiện khớp lệnh (đúng các trường của `exchange/contracts`), JSON chặt |
| `ledger/Posting.java` | Một dòng bút toán; `forTrade` sinh 5 chân của một giao dịch |
| `ledger/Ledger.java` | Schema, lệnh `deposit` / `settle` / `recordPoison`, retry, kiểm tra bất biến |
| `settlement/SettlementWorker.java` | Vòng poll → ghi DB → commit offset |
| `Main.java` | CLI `settle` (chạy worker) và `simulate` (demo + đo) |

## 2. Vì sao là cổng và adapter

Back-office không nên biết nó đang nói với Kafka hay với broker tự viết. Nó chỉ cần bốn điều, ghi trong Javadoc của `EventBus`:

1. Một partition mỗi topic, thứ tự toàn phần trong topic.
2. `publish` chỉ trả về khi broker đã ghi bền, và trả về offset.
3. Consumer của group G bắt đầu ở offset G đã commit, hoặc từ đầu nếu G chưa commit lần nào.
4. Giao **ít nhất một lần** (at-least-once): bản ghi sau lần commit cuối sẽ được giao lại sau khi khởi động lại.

Bộ test `EventBusContract` viết đúng bốn điều đó thành 10 test, rồi chạy nguyên bộ trên từng adapter. Adapter nào qua hết thì worker không phân biệt được nó với adapter khác. Đó là bằng chứng mà ROADMAP yêu cầu: *cùng bộ test xanh trên hai profile*.

Kafka adapter cố ý **không** dùng `subscribe()` (tham gia consumer group, có rebalance). Nó dùng `assign(partition 0)` và vẫn đặt `group.id`. Kafka cho phép cách này: offset của group vẫn đọc được bằng `committed()` và ghi được bằng `commitSync()`. Nhờ vậy ngữ nghĩa khớp đúng với loopmq, vốn chưa có rebalance. Chia partition cho nhiều instance là việc của giai đoạn sau.

## 3. Mô hình dữ liệu

```sql
CREATE TABLE ledger_journal (            -- một dòng mỗi sự kiện
    event_id   TEXT PRIMARY KEY,         -- khóa idempotency: "exec:<executionId>", "dep:..."
    kind       TEXT NOT NULL,            -- DEPOSIT | TRADE | REJECTED | POISON
    detail     TEXT NOT NULL,
    created_ms BIGINT NOT NULL);

CREATE TABLE ledger_postings (           -- bất biến, chỉ thêm
    event_id TEXT NOT NULL, seq INT NOT NULL,
    account  TEXT NOT NULL, asset TEXT NOT NULL,
    amount   BIGINT NOT NULL,            -- đơn vị nhỏ nhất (cent, cổ phiếu); dương = vào tài khoản
    PRIMARY KEY (event_id, seq));

CREATE TABLE ledger_balances (           -- cache = SUM(postings) theo (account, asset)
    account TEXT NOT NULL, asset TEXT NOT NULL,
    balance BIGINT NOT NULL,
    PRIMARY KEY (account, asset));
```

SQL này chạy nguyên văn trên cả loopdb lẫn PostgreSQL. Nó chỉ dùng INT/TEXT, khóa chính nhiều cột, `ON CONFLICT DO NOTHING` và giao dịch SERIALIZABLE. Không dùng `FOR UPDATE`, `JSONB`, `IDENTITY`, `CHECK` hay `ON CONFLICT DO UPDATE`, vì loopdb chưa có những thứ đó. `PostgresLedgerTest` chạy cùng bộ test trên PostgreSQL 17 ở CI để chứng minh tính khả chuyển.

### Bút toán kép là gì, cụ thể

Mua 5 ACME giá 100,00 USD, phí 10 bps mỗi bên (50 cent):

| account | asset | amount |
|---|---|---|
| `acct:buyer` | USD | −50.050 |
| `acct:seller` | USD | +49.950 |
| `house:fees` | USD | +100 |
| `acct:buyer` | ACME | +5 |
| `acct:seller` | ACME | −5 |

Tổng theo từng asset bằng 0: USD (−50.050 + 49.950 + 100 = 0), ACME (5 − 5 = 0). Tiền không tự sinh ra, không tự mất đi. Nạp tiền là chuyển từ tài khoản `external`, nên tài khoản này âm đúng bằng số tiền đang nằm trong hệ thống.

Sổ cũ của `exchange/backoffice-spring` là **sổ đơn**: mỗi dòng `ledger_entries` ghi một biến động của một ví, và không có ràng buộc nào buộc chúng khớp nhau. Sổ kép biến "tiền có bị in ra không" thành một câu SQL kiểm được (mục 6).

Tiền luôn là `long` theo đơn vị nhỏ nhất, không bao giờ là `double`. `price × quantity` dùng `Math.multiplyExact`, nên tràn số thì ném lỗi chứ không quay vòng thành số âm.

## 4. Luồng một lệnh `settle`

```
SettlementWorker.runOnce
 ├─ consumer.poll(200 ms, 100)                       ── bus: Fetch từ offset hiện tại
 ├─ với mỗi record: ExecutionCodec.decode + Command.trade
 │     (lỗi decode / tràn số  →  Command.poison, không ném)
 ├─ ledger.applyAll(cmds)                            ── MỘT giao dịch DB cho cả batch
 │    └─ inTx(c -> for cmd: applyIn(c, cmd))
 │         ├─ 1. đọc số dư các tài khoản bị trừ       SELECT balance ... WHERE account=? AND asset=?
 │         │      thiếu tiền → kind = REJECTED
 │         ├─ 2. cổng idempotency                     INSERT INTO ledger_journal ... ON CONFLICT DO NOTHING
 │         │      0 dòng → DUPLICATE, bỏ qua lệnh này
 │         └─ 3. postings + balances (JDBC batch)    INSERT postings ×5 │ INSERT balances ×5 │ UPDATE balances ×5
 │       COMMIT                                       ── loopdb: ghi WAL + fsync
 ├─ hook (chỉ test dùng: giả lập crash ở đây)
 └─ consumer.commit(lastOffset + 1)                   ── bus: CommitOffset (loopmq: fsync + rename)
```

Thứ tự **DB commit rồi mới offset commit** là quyết định quan trọng nhất của module. [ledger 02](02-delivery-semantics.md) phân tích từng điểm crash.

### Vì sao đọc rồi mới ghi vẫn an toàn

"Kiểm tra số dư rồi trừ tiền" là kiểu lỗi kinh điển (lost update, write skew). Hai giao dịch cùng đọc thấy 100, cùng trừ 80, kết quả −60. Có ba cách chặn:

| Cách | Cơ chế | Ở đây |
|---|---|---|
| Khóa bi quan | `SELECT ... FOR UPDATE` khóa dòng | Sàn cũ dùng `FOR UPDATE NOWAIT`. loopdb chưa có |
| Ràng buộc DB | `CHECK (balance >= 0)` | loopdb chưa có `CHECK` |
| **SERIALIZABLE + retry** | DB phát hiện xung đột, hủy một bên với `40001` | **Chọn cách này**, chạy được trên cả hai DB |

Trên loopdb, giao dịch lấy snapshot đọc ở câu SELECT đầu tiên. Khi gặp lệnh ghi đầu tiên, session xin quyền writer. Nếu trong lúc đó đã có ai commit (`mx` của snapshot khác `mx` hiện tại), loopdb trả `40001`. Đây chính là luật `SQLITE_BUSY_SNAPSHOT` (xem [loopdb 07](../loopdb/07-sql-layer.md)). Trên PostgreSQL, `setTransactionIsolation(SERIALIZABLE)` bật SSI (Serializable Snapshot Isolation). SSI theo dõi phụ thuộc đọc-ghi giữa các giao dịch và hủy một bên khi có chu trình nguy hiểm.

`Ledger.inTx` chạy lại giao dịch khi gặp:

| SQLSTATE | Nghĩa | Hành động |
|---|---|---|
| `40001` | serialization_failure | rollback, backoff, chạy lại trên dữ liệu mới |
| `40P01` | deadlock (PostgreSQL) | như trên |
| `55P03` | loopdb chờ writer quá hạn | như trên |
| `08xxx`, `57P01`, `25P03` | mất kết nối, server tắt, timeout giữ writer | bỏ kết nối, kết nối lại, chạy lại |

Backoff là **exponential với full jitter**: ngủ ngẫu nhiên trong `[0, min(cap, base·2^n)]`. Nếu không có jitter, các writer cùng bị hủy sẽ cùng thức dậy và va nhau lần nữa. Lỗi kết nối dùng trần lớn hơn (2 s) vì server cần thời gian khởi động lại.

**COMMIT lỗi là trường hợp mơ hồ.** Socket chết lúc chờ trả lời COMMIT thì không biết giao dịch đã vào đĩa hay chưa. Chạy lại vẫn an toàn, vì lệnh nào cũng bắt đầu bằng cổng idempotency. Nếu lần trước đã commit, lần chạy lại nhận `DUPLICATE` và không ghi gì. Test `kill_9_database_mid_stream...` dựa đúng vào điều này.

Các chân bút toán được **sắp theo (account, asset)**. Trên PostgreSQL, hai settlement chạm cùng tài khoản sẽ luôn khóa dòng theo cùng một thứ tự, nên không thể giữ khóa chéo nhau (deadlock). loopdb có một writer duy nhất nên không bao giờ deadlock, nhưng code phải đúng cho cả hai DB.

### Kiểm tra tiền trên hiệu ứng ròng

`applyIn` cộng các chân theo (account, asset) trước khi kiểm tra. Self-trade (mua của chính mình) có hiệu ứng ròng là −100 USD tiền phí và 0 ACME, nên chỉ cần đủ tiền phí. Nếu kiểm tra từng chân riêng thì sẽ đòi đủ 50.050 USD một cách vô lý. Test: `self_trade_only_needs_the_fees...`.

### REJECTED vẫn được ghi

Settlement thiếu tiền không bị bỏ qua lặng lẽ. Nó được ghi một dòng journal `REJECTED` kèm lý do, và không có posting nào. Lần giao lại sau đó nhận `DUPLICATE`, nên quyết định là **cuối cùng**. Không thể có chuyện lần đầu thiếu tiền bị từ chối, lần giao lại sau một khoản nạp thì được chấp nhận: kết quả không phụ thuộc vào thời điểm redelivery.

### Poison message

Bản ghi không decode được, hoặc `price × qty` tràn `long`, sẽ không bao giờ xử lý được, có retry bao nhiêu cũng vậy. Nếu worker ném lỗi, nó sẽ không bao giờ commit offset và kẹt vĩnh viễn ở bản ghi đó. Kafka gọi đây là poison pill. Worker ghi một journal `POISON` với khóa `poison:<topic>/<partition>/<offset>`, rồi đi tiếp. Khóa theo vị trí nên idempotent, và người vận hành vẫn thấy được bản ghi hỏng. Hệ thống lớn thường đẩy bản ghi đó sang một topic DLQ (dead-letter queue). Ở đây sổ cái chính là nơi lưu, vì nó đã bền và có audit.

## 5. Một giao dịch cho cả batch, và JDBC batch

Lần đo đầu tiên (2.000 settlement, loopmq + loopdb, laptop Windows) chỉ đạt khoảng **107 settlement/giây**. Phân tích: mỗi settlement gồm khoảng 18 câu lệnh, mỗi câu một round trip, cộng một COMMIT có fsync.

| Thay đổi | Cơ chế | settlement/s |
|---|---|---|
| Ban đầu | 18 round trip + 1 fsync mỗi settlement | ~107 |
| JDBC batch cho 5 chân | pgjdbc gửi mọi Bind/Execute của batch rồi **một** Sync: 15 câu còn 3 round trip | ~192 |
| + một giao dịch mỗi poll batch (10 bản ghi) | 1 fsync chia cho 10 settlement | ~378 |
| batch 100 / 500 | thêm bản ghi mỗi fsync | ~323 / ~376 |

(Một lần chạy, laptop, 2026-12-03, `Main simulate --trades 2000`. Thời gian đã trừ 2 giây chờ rỗi ở cuối.)

Vì sao chững lại ở khoảng 350/s: sau khi chia fsync, mỗi settlement vẫn còn khoảng 6 round trip (2 SELECT số dư, 1 INSERT journal, 3 batch). Đo bằng một benchmark JDBC riêng, mỗi round trip trên máy này mất **~300–380 µs**. Con số dao động mạnh giữa các lần đo, có lần chỉ ~100 µs. Đó là đặc tính của loopback trên laptop: khi luồng ngủ chờ socket, CPU hạ xung và vào C-state sâu, đánh thức lại mất hàng chục tới hàng trăm µs (xem [OS 05 §4](../os/05-atomic-replace-and-socket-teardown.md#4-độ-trễ-loopback-không-phải-là-hằng-số)). Ở mức đó, 6 round trip là ~2 ms, khớp với ~350/s.

Đánh đổi của giao dịch theo batch:

- Một lỗi `40001` làm cả batch chạy lại. Mọi lệnh được đánh giá lại từ đầu, vẫn đúng, nhưng tốn hơn khi tranh chấp cao.
- Lỗi không retry được ở một lệnh làm cả batch thất bại. Worker dừng, offset không được commit, batch sẽ được giao lại.
- Độ trễ của bản ghi đầu batch tăng thêm thời gian xử lý cả batch.

`transactionPerBatch(false)` quay về một giao dịch mỗi bản ghi. Test `one_transaction_per_record_gives_the_same_balances...` chứng minh hai chế độ cho cùng số dư.

Hướng tăng tiếp (giai đoạn 5): đọc số dư của cả batch bằng một câu `WHERE (account, asset) IN (...)`; pipeline nhiều batch trên nhiều kết nối, để tận dụng [group commit của loopdb](../loopdb/11-group-commit.md) (một kết nối thì không có gì để gom).

## 6. Bất biến được kiểm sau mọi test

`Ledger.checkInvariants()` tính lại mọi thứ từ `ledger_postings` trong một snapshot:

1. Mỗi asset: `SUM(amount) = 0`.
2. Mỗi dòng `ledger_balances` bằng `SUM(postings)` của (account, asset) đó.
3. Không tài khoản khách hàng (`acct:*`) nào âm.
4. Không posting nào thiếu dòng journal (`LEFT JOIN ... WHERE j.event_id IS NULL`), tức là không có bút toán ghi dở.

`@AfterEach` của mọi test sổ cái và test pipeline gọi hàm này. Kết quả phải là danh sách rỗng.

## 7. Test list giai đoạn 3

| Lớp | Chạy trên | Số test | Nội dung |
|---|---|---|---|
| `EventBusContract` | InMemory, **loopmq**, **Kafka/Redpanda** | 10 × 3 | offset liên tiếp từ 0; thứ tự + key + value nhị phân (đủ 256 byte); group mới bắt đầu từ đầu, khởi động lại thì tiếp tục từ offset đã commit; chưa commit thì được giao lại; group độc lập; `maxRecords`; poll hết hạn khi rỗng; poll thấy bản ghi đến trong lúc chờ; 4 producer song song nhận offset khác nhau và giữ thứ tự riêng; value 512 KiB |
| `LoopMqEventBusTest` (thêm) | loopmq | 3 | **kill -9 broker**: bản ghi đã ACK và offset đã commit còn nguyên; client báo lỗi ngay khi broker chết; api key lạ được trả lỗi thay vì treo |
| `LedgerContract` | **loopdb**, **PostgreSQL** | 9 × 2 | trade chuyển tiền, cổ phiếu, phí; trùng execution → một lần; nạp tiền idempotent; thiếu 1 cent → REJECTED, ghi lại, quyết định cuối cùng; vừa đủ tiền → về 0; thiếu cổ phiếu; self-trade; tràn số bị chặn trước DB; **8 luồng tranh 1 tài khoản → đúng 40/80 lệnh qua, không âm, có retry** |
| `LoopDbLedgerTest` (thêm) | loopdb | 1 | **kill -9 database giữa 300 lần ghi**, khởi động lại cùng file: đủ 300, không trùng, bất biến đúng |
| `SettlementPipelineContract` | InMemory, **loopmq**, **Kafka/Redpanda** (DB: loopdb) | 4 × 3 | 150 trade + 10 trùng + 2 poison khớp mô hình; **crash sau DB commit, trước offset commit** → giao lại 20, áp dụng 0 lần thêm; giao dịch mỗi bản ghi = mỗi batch; hai group độc lập |
| `ExecutionCodecTest` | — | 3 | đọc JSON kiểu Jackson; từ chối số thực, thiếu trường, trùng khóa, tràn `long`; các chân cân và có thứ tự |

Trên máy dev không có Docker: **44 test chạy, 44 xanh**, các lớp Kafka/PostgreSQL được skip. Ở CI (job `ledger`), `LEDGERLINE_REQUIRE=loopdb,loopmq,kafka,postgres` biến skip thành lỗi, nên đủ 67 test (44 + 10 Kafka contract + 4 Kafka pipeline + 9 PostgreSQL) phải chạy.

**Chaos test tìm ra một cái bẫy của driver.** Ở lần chạy lặp thứ hai, test kill -9 loopdb đỏ với `AssertionError: pgStatement.getConnection().getAutoCommit() should not throw`, ném từ `BatchResultHandler` của pgjdbc 42.7.7. Khi socket chết đúng lúc `executeBatch`, pgjdbc gọi `getAutoCommit()` trên kết nối đã hỏng, và ở đó nó có một câu `assert false`. Surefire chạy test với `-ea` cho **mọi** package, nên lỗi lẽ ra là `SQLException 08006` (mà `inTx` biết retry) biến thành một `Error` không ai bắt. JVM production không bật `-ea`, nên không gặp. Cách sửa: `pom.xml` đặt `-da:org.postgresql...` để test JVM giống production. Assert của code mình vẫn bật. Không sửa bằng cách bắt `AssertionError`: bắt `Error` sẽ che cả lỗi thật.

Sau khi sửa: 80 vòng kill -9 liên tiếp (40 lần chạy test thật + 40 vòng stress trong một JVM) đều sạch. Trước đó có **một** lần đỏ không lưu được log, và chưa tái hiện lại được; fixture giờ giữ output của mọi lần khởi động để lần sau có đủ dữ kiện.

**Mutation đã thử:** bỏ cổng idempotency (`executeUpdate() == 0 → DUPLICATE`) → 6 test đỏ (trùng execution, nạp trùng, REJECTED giao lại, cả 3 test pipeline trên loopmq).

## 8. Chạy

```bash
# 1. build hai server
(cd loopdb && cargo build --release --bin loopdb-server)
(cd loopmq && cmake -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build --target loopmq-broker)

# 2. test (Kafka / PostgreSQL chỉ chạy khi có biến môi trường)
cd ledger && mvn test
KAFKA_BOOTSTRAP=localhost:9092 LEDGER_PG_URL=jdbc:postgresql://localhost:5432/exchange \
  LEDGER_PG_USER=exchange LEDGER_PG_PASSWORD=... mvn test

# 3. demo end-to-end
../loopdb/target/release/loopdb-server --data ledger.db --listen 127.0.0.1:5433 &
../loopmq/build/loopmq-broker --data mq-data --port 9093 &      # 9092 trùng Redpanda của exchange
mvn -q dependency:build-classpath -Dmdep.outputFile=cp.txt
java -cp "target/classes:$(cat cp.txt)" dev.ledgerline.Main simulate \
     --bus loopmq://127.0.0.1:9093 --db jdbc:postgresql://127.0.0.1:5433/ledger --trades 2000
```

Nối với sàn thật (chưa kiểm chứng, vì máy dev chưa có Docker): gateway của `exchange` publish `Execution` dạng JSON lên `trading-executions` của Redpanda, và `ExecutionCodec` đọc được định dạng đó (test `reads_what_jackson_writes`). Lệnh dưới đây sẽ settle lệnh khớp thật vào loopdb:

```bash
java ... dev.ledgerline.Main settle --bus kafka://localhost:9092 --db jdbc:postgresql://127.0.0.1:5433/ledger
```

## 9. Giới hạn cố ý

| Giới hạn | Hệ quả | Hướng nâng cấp |
|---|---|---|
| Một partition mỗi topic | Thông lượng một consumer; thứ tự toàn phần | Chia partition theo tài khoản; rebalance (Kafka group protocol) |
| loopmq không có long-poll | Consumer rỗi vẫn hỏi lặp, sleep tối đa 50 ms | Fetch chờ trên broker (`fetch.max.wait.ms`), cần event loop của giai đoạn 4 |
| Gateway của `exchange` publish fire-and-forget (`send()` không chờ, lỗi chỉ log) | Mất execution nếu broker lỗi, **trước** cả bus | Transactional outbox ở phía engine/gateway |
| Không có `CHECK (balance >= 0)` trong DB | Chặn âm nằm ở ứng dụng + bất biến kiểm sau | Thêm `CHECK` cho loopdb |
| Ledger chưa bật xác thực DB (loopdb `trust`) | Chỉ chạy localhost | loopdb đã có [SCRAM-SHA-256](../loopdb/12-scram-authentication.md); còn thiếu TLS |

## Câu hỏi tự kiểm tra

1. Vì sao commit offset trước rồi mới ghi DB là sai với tiền, còn chấp nhận được với log analytics?
2. COMMIT trả về lỗi mạng. Giao dịch đã vào đĩa chưa? Code xử lý thế nào mà không cần biết?
3. Hai settlement trên PostgreSQL chạm cùng hai tài khoản theo thứ tự ngược nhau. Điều gì xảy ra nếu không sắp xếp các chân?
4. Vì sao một settlement bị từ chối vẫn phải ghi dòng journal?
5. Gộp 100 settlement vào một giao dịch thì được gì, mất gì? Khi nào không nên gộp?
6. Vì sao Kafka adapter dùng `assign()` chứ không dùng `subscribe()`?
