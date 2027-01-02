# 08 — Giao thức PostgreSQL, server và socket ở tầng hệ điều hành

[← 07 Tầng SQL](07-sql-layer.md) · [Mục lục](../README.md) · Nền: [OS 03 — epoll, io_uring, IOCP](../os/03-epoll-and-io-models.md)

loopdb nói **giao thức PostgreSQL v3**, nên driver JDBC chính thức, `psql`, và mọi thư viện PostgreSQL kết nối được mà không cần sửa gì. Mã: `src/pgwire.rs` (khoảng 700 dòng) và `src/bin/loopdb-server.rs`.

```bash
cargo run --release --bin loopdb-server -- --data ./ledger.db            # nghe 127.0.0.1:5433
py -3 tools/pgclient.py --port 5433                                      # REPL nhỏ thay psql
java -cp postgresql-42.7.7.jar tests/jdbc/JdbcSmoke.java 5433            # JDBC thật
```

## 1. Khung message

Sau bước khởi tạo, mọi message đều có dạng:

```
┌──────┬────────────────────────┬──────────────────────┐
│ loại │ int32 độ dài (big-end.)│ thân (độ dài − 4)    │
│ 1 B  │ tính cả 4 byte này     │                      │
└──────┴────────────────────────┴──────────────────────┘
```

Số nguyên là big-endian ("network byte order"), chuỗi kết thúc bằng byte `0`. Riêng message khởi tạo không có byte loại, vì nó có trước khi biết hai bên nói phiên bản nào.

**Độ dài do client gửi, tức là dữ liệu không tin được.** Server từ chối:

- message lớn hơn 64 MiB (`MAX_MESSAGE`);
- message khởi tạo ngoài khoảng 8–10.000 byte.

Nếu không có giới hạn này, một header `Q` kèm độ dài 2 GiB sẽ khiến server cấp phát 2 GiB cho mỗi kết nối, tức một lỗ hổng từ chối dịch vụ. Test `hostile_input_is_rejected_not_allocated` gửi đúng header đó và chờ nhận `08P01`. Mọi lần đọc bên trong thân message (`Msg::bytes`, `cstr`) cũng kiểm tra biên, nên không có panic khi gặp input hỏng.

## 2. Khởi tạo kết nối

```
client                                      server (một thread mới)
  │── SSLRequest (8 byte, mã 80877103) ──────►│
  │◄──────────────────────────────── 'N' ────│  không có TLS, client tiếp tục dạng rõ
  │── StartupMessage (3.0, user, database) ──►│
  │◄── R AuthenticationOk ───────────────────│  sau SCRAM nếu có --auth-file (loopdb 12)
  │◄── S ParameterStatus × 8 ────────────────│  server_version=16.0, client_encoding=UTF8,
  │                                           │  standard_conforming_strings=on, TimeZone=UTC...
  │◄── K BackendKeyData (pid, secret) ───────│  dùng cho CancelRequest (chưa hỗ trợ)
  │◄── Z ReadyForQuery 'I' ──────────────────│  I = rảnh, T = trong giao dịch, E = giao dịch hỏng
```

`server_version` bắt đầu bằng `16.0` vì JDBC phân tích chuỗi này để bật/tắt tính năng. Byte trạng thái trong `Z` lấy từ `Session::status()` (doc 07 §7). Nhờ byte này, driver biết đang ở trong giao dịch hay không.

## 3. Simple query (`Q`)

```
client: Q "CREATE TABLE t (...); INSERT ...; SELECT * FROM t"
server: C "CREATE TABLE"
        C "INSERT 0 2"
        T RowDescription (tên cột, OID kiểu, định dạng)
        D DataRow  ×n                (giá trị dạng text, NULL = độ dài −1)
        C "SELECT 2"
        Z 'I'
```

- Một chuỗi có thể chứa nhiều câu lệnh. Câu lệnh lỗi tạo `E` ErrorResponse, các câu sau bị bỏ qua, rồi vẫn gửi `Z`.
- Chuỗi rỗng trả `I` EmptyQueryResponse.
- Test `startup_and_simple_query` kiểm tra đúng thứ tự từng byte loại: `CCTDDCZ`, `IZ`, `TDCEZ`.

**Đơn giản hóa:** PostgreSQL chạy cả chuỗi nhiều câu lệnh trong một giao dịch ngầm. loopdb chạy từng câu ở chế độ autocommit, trừ khi chuỗi có `BEGIN`.

## 4. Extended query: luồng JDBC dùng

JDBC (và mọi driver hiện đại) tách một truy vấn thành 5 message và **gửi liền một mạch** trong một lần `write`, rồi mới chờ trả lời. Cách gửi này gọi là pipelining.

```
client ──► P Parse    (tên stmt, SQL có $1.., OID kiểu tham số [0 = để server suy])
       ──► B Bind     (portal, stmt, định dạng tham số, giá trị tham số, định dạng kết quả)
       ──► D Describe ('P' portal hoặc 'S' statement)
       ──► E Execute  (portal, max_rows)
       ──► S Sync
server ◄── 1 ParseComplete
       ◄── 2 BindComplete
       ◄── T RowDescription   (hoặc n NoData)
       ◄── D DataRow ×n
       ◄── C CommandComplete
       ◄── Z ReadyForQuery
```

| Khái niệm | Trong loopdb |
|---|---|
| **Prepared statement** (`Parse`) | `Prepared { stmt: AST, param_types, param_oids }` theo tên; tên rỗng `""` là statement vô danh, bị thay ở lần Parse sau |
| **Portal** (`Bind`) | Statement + giá trị tham số đã giải mã + định dạng kết quả. Một statement có thể bind nhiều lần (batch insert của JDBC: 1 Parse, 50 cặp Bind/Execute) |
| **Describe 'S'** | `ParameterDescription` (OID từng tham số) + `RowDescription`. Server phải **plan** câu lệnh để biết cột trả về, nên Parse/Describe đọc catalog bằng snapshot hiện tại |
| **Định dạng** | 0 = text, 1 = binary. Binary: `bigint` 8 byte big-endian, `boolean` 1 byte, `text` UTF-8. JDBC xin binary cho cột số sau khi một statement chạy đủ `prepareThreshold` lần |

**Xử lý lỗi trong pipeline.** Lỗi ở bất kỳ message nào làm server gửi `E`, rồi **bỏ qua mọi message cho tới `Sync`** (`skip_until_sync`), sau đó trả một `Z` duy nhất. Lý do: client đã gửi sẵn Bind/Execute phía sau. Nếu server cố chạy chúng, chúng sẽ dùng một statement không tồn tại. Test `extended_protocol_and_error_recovery` kiểm tra hai trường hợp: Parse lỗi (`EZ`) và Bind với tham số `"abc"` cho kiểu bigint (`1EZ`, mã `22P02`).

### 4.1 Một lỗi thật gặp khi chạy JDBC

Lần chạy JDBC đầu tiên hỏng ở `PreparedStatement.getMetaData()`:

```
IllegalArgumentException: Can't change resolved type for param: 1 from 23 to 20
```

- **Nguyên nhân:** `setInt` khiến JDBC khai tham số là `int4` (OID 23) trong Parse. loopdb suy ra kiểu nội bộ `bigint` và trả lại OID 20 trong ParameterDescription. Driver coi đó là mâu thuẫn.
- **Cách PostgreSQL làm:** kiểu do client khai báo được giữ nguyên.
- **Cách sửa:** `Prepared.param_oids` lưu OID client đã khai (nếu loopdb hiểu kiểu đó). Server chỉ trả OID tự suy khi client gửi 0. Giá trị vẫn được giải mã về `bigint` (`decode_param` nhận int2/int4/int8).

Bài học: tuân thủ giao thức bao gồm cả những chỗ đặc tả không nói, mà chỉ client thật mới lộ ra. Vì vậy JDBC thật nằm trong CI, không chỉ client tự viết.

### 4.2 Kết quả JDBC

`tests/jdbc/JdbcSmoke.java` với `postgresql-42.7.7.jar` (đúng SHA của Maven Central), `prepareThreshold=1`, **23/23 check xanh** (2026-12-02):

- `isValid()` gửi query rỗng; `getDatabaseProductVersion()`;
- batch 50 INSERT qua một PreparedStatement;
- tham số `setInt` / `setBoolean` / `setLong`, kết quả binary, `ORDER BY ... LIMIT ?`;
- chuyển tiền trong `setAutoCommit(false)` với `UPDATE ... RETURNING balance`, rồi commit; rollback xóa thay đổi; tổng tiền được bảo toàn;
- mã lỗi `23505` (trùng khóa), `22012` (chia 0), `25P02` (giao dịch hỏng), rồi kết nối vẫn dùng tiếp được;
- tham số NULL (`setNull`) với `coalesce` và `IS NULL`.

## 5. Mô hình thread: mỗi kết nối một thread

```
main thread: loop { accept() → spawn thread "conn-N" }
thread conn-N: loop {
    read_exact(5 byte header)     ← blocking: thread ngủ trong kernel tới khi có dữ liệu
    read_exact(thân)
    session.execute(...)          ← có thể chờ writer slot (Condvar), đọc trang, fsync
    write DataRow vào BufWriter
    flush tại ReadyForQuery        ← một syscall write()/send() cho cả câu trả lời
}
```

**Vì sao chọn thread-per-connection** (so sánh đầy đủ ở [OS 03](../os/03-epoll-and-io-models.md)):

- **Số kết nối nhỏ.** Back-office dùng connection pool khoảng 10–20 kết nối. Chi phí của thread chỉ là vấn đề ở hàng chục nghìn kết nối (bài toán C10K).
- **Công việc là chặn (blocking).** Một câu lệnh có thể chờ writer slot tới 5 giây, đọc trang từ đĩa, gọi fsync. Trong event loop epoll, mọi việc đó phải chuyển sang thread pool, nếu không một fsync sẽ chặn mọi client.
- **Trạng thái nằm tự nhiên trên stack.** Session, prepared statement và giao dịch đang mở là biến cục bộ của thread. Ở mô hình event loop, chúng phải thành máy trạng thái tường minh.
- **PostgreSQL làm tương tự**, thậm chí nặng hơn: một *process* cho mỗi kết nối. Khi cần hàng nghìn client, người ta đặt PgBouncer (một event loop) phía trước. loopdb cũng có thể làm vậy.

**Chi phí thật của một thread:**

| Tài nguyên | Chi phí |
|---|---|
| Stack | Rust dành 2 MiB không gian địa chỉ ảo, nhưng chỉ các trang thật sự dùng mới tốn RAM (OS 04: bộ nhớ ảo và RSS) |
| Tạo thread | Một syscall `clone()` trên Linux, `CreateThread` trên Windows, cỡ vài chục µs. Không đáng kể so với một lần TCP handshake |
| Đổi ngữ cảnh | Một vài µs, khi thread ngủ trên `recv()` rồi được đánh thức |

**Giới hạn `--max-connections`** (mặc định 64): vượt ngưỡng thì client nhận `53300 too_many_clients` rồi bị đóng kết nối, thay vì server tạo thread vô hạn và cạn bộ nhớ hoặc file descriptor. Test `connection_limit` kiểm tra hành vi này.

## 6. Dưới API: socket trong kernel

### 6.1 `accept()` và hai hàng đợi

```
SYN ──► [SYN queue: bắt tay dở]  ──ACK──►  [accept queue: bắt tay xong]  ──accept()──► fd mới
```

- Kernel tự hoàn tất bắt tay ba bước (three-way handshake) mà không cần server. `accept()` chỉ lấy một kết nối đã xong ra khỏi hàng đợi.
- Khi accept queue đầy (server accept chậm), Linux bỏ ACK cuối, client gửi lại, và độ trễ kết nối tăng vọt.
- Độ dài hàng đợi là tham số `backlog` của `listen()`, bị chặn bởi `net.core.somaxconn`. `std::net::TcpListener` của Rust dùng một backlog cố định; muốn chỉnh thì phải tạo socket bằng crate `socket2` hoặc gọi API hệ thống trực tiếp.

Lỗi `EMFILE` (hết file descriptor) ở `accept()` không được làm chết server: `serve()` ghi log rồi tiếp tục.

### 6.2 Một `recv()` blocking đi đâu

1. Thread gọi `recv(fd)` → syscall vào kernel. Bộ đệm nhận của socket rỗng → thread bị đưa vào **wait queue** của socket và ngủ (trạng thái `S` trong `ps`). Nó không tốn CPU.
2. Gói tin tới card mạng → card ghi vào RAM bằng DMA → ngắt cứng (hard IRQ) → kernel xử lý trong softirq/NAPI → TCP xếp dữ liệu vào bộ đệm nhận của socket → **đánh thức** wait queue.
3. Scheduler cho thread chạy lại, `recv()` sao chép dữ liệu từ bộ đệm kernel sang bộ nhớ user rồi trả về.

epoll dùng đúng wait queue này. Khác biệt duy nhất: thay vì thread ngủ trên **một** socket, epoll treo callback lên wait queue của **nhiều** socket và đánh thức một thread khi bất kỳ socket nào sẵn sàng (OS 03 §2).

### 6.3 `BufReader` / `BufWriter`: ít syscall hơn

Mỗi syscall tốn cỡ 100 ns tới vài µs (chuyển chế độ user → kernel, và rẻ hơn nữa nếu không có giảm nhẹ Spectre). JDBC gửi Parse/Bind/Describe/Execute/Sync trong **một** gói TCP:

- `BufReader` 64 KiB đọc cả gói bằng một `recv()`, rồi `read_exact` lấy từng message từ bộ nhớ;
- `BufWriter` gom mọi message trả lời và chỉ `flush()` (một `send()`) ở `ReadyForQuery`.

Một vòng hỏi đáp vì thế tốn khoảng 2 syscall mạng thay vì khoảng 10.

**Nhiều `ReadyForQuery` trong một lần gửi.** Client pipeline không chỉ gửi năm message của một câu lệnh. Nó có thể gửi nhiều câu lệnh liền nhau (`BEGIN`, `INSERT`, `COMMIT` thành ba message `Q` trong một `write`, như pipeline mode của libpq), rồi mới đọc. Khi đó `ready()` không flush nếu trong `BufReader` **đã có trọn một message kế tiếp** (`complete_message`). Server trả lời message đó trước, và các câu trả lời đi chung một `send()`. Đo bằng `strace` với 8 kết nối: từ 3,0 xuống 1,00 `sendto` mỗi giao dịch ([kernel 03 §13](../kernel/03-ebpf-fsync-latency.md)).

Vì sao phải là message **trọn vẹn**, chứ không chỉ "bộ đệm còn byte":
- lần đọc kế tiếp chắc chắn không chặn, nên không bao giờ có câu trả lời nằm trong bộ đệm ghi trong lúc thread ngủ trong `recv()`;
- nếu chỉ có nửa message, client có thể đang chờ câu trả lời rồi mới gửi nốt phần còn lại. Giữ câu trả lời lại thì cả hai bên chờ nhau mãi.

Test `a_reply_is_not_held_for_a_half_sent_message` cắt message thứ hai giữa trường độ dài. Đổi điều kiện thành "bộ đệm không rỗng" thì test đó treo, và hết hạn sau 10 giây. `Terminate` (`X`) flush trước khi đóng, để các câu trả lời đã giữ lại không bị mất. Thứ tự và trạng thái giao dịch của một pipeline được kiểm bởi `pipelined_queries_are_answered_in_order`.

### 6.4 `TCP_NODELAY`: Nagle và delayed ACK

- **Nagle** (RFC 896) giữ các gói nhỏ lại khi còn dữ liệu chưa được ACK, để gom thành gói lớn.
- **Delayed ACK** ở phía nhận chờ tới khoảng 40 ms (Linux) hoặc 200 ms (Windows) để gửi ACK kèm dữ liệu trả lời.

Gộp lại: client gửi hai mẩu nhỏ liên tiếp; mẩu thứ hai bị Nagle giữ chờ ACK, còn ACK bị phía kia giữ chờ dữ liệu. Kết quả là **kẹt khoảng 40 ms**. Giao thức hỏi-đáp với message nhỏ (database, RPC) gần như luôn bật `TCP_NODELAY`. loopdb bật nó cho mọi kết nối, và `pgclient.py` cũng bật. Vì đã tự gom bằng `BufWriter`, ta không mất gì khi tắt Nagle.

### 6.5 Backpressure: client đọc chậm

Khi client đọc chậm, bộ đệm gửi của socket trong kernel đầy, `send()` **chặn** thread, và executor dừng giữa câu SELECT. Đó là backpressure tự nhiên: server không đọc B+tree nhanh hơn client tiêu thụ, nên bộ nhớ không phình ra.

Tác dụng phụ quan trọng: trong lúc chờ, câu lệnh vẫn **giữ snapshot**. Snapshot cũ làm checkpoint không reset được WAL (doc 03 §5), nên WAL lớn dần. Đây cũng là lý do giao dịch dài trong PostgreSQL chặn VACUUM. Hướng xử lý: giới hạn thời gian câu lệnh (`statement_timeout`) và giám sát "snapshot cũ nhất" (giai đoạn 5).

### 6.6 Client chết, client im lặng

| Tình huống | Server thấy gì | Kết quả |
|---|---|---|
| Client đóng kết nối bình thường hoặc bị kill | Kernel phía client gửi FIN (hoặc RST) → `recv()` trả 0 hoặc lỗi | Thread kết thúc, `Session` bị drop, `WriteTxn` bị drop → **rollback**, writer slot được trả |
| Client treo nhưng TCP còn sống, trong lúc **giữ writer** | Không có byte nào tới | **`idle_in_transaction` timeout**: socket có `SO_RCVTIMEO` = 30 s chỉ khi session giữ writer; hết hạn → `recv()` trả `EAGAIN` (Linux) hoặc `WSAETIMEDOUT` (Windows) → gửi `FATAL 25P03`, rollback, đóng |
| Máy client mất mạng hẳn (rút cáp) | Không có FIN; `recv()` chờ mãi | Nếu đang giữ writer thì timeout ở trên xử lý; nếu không thì thread chờ, tốn RAM nhưng không chặn ai. Hướng nâng cấp: TCP keepalive (`SO_KEEPALIVE`) |

Vì sao timeout quan trọng: loopdb chỉ có **một** writer. Một client `BEGIN; UPDATE ...` rồi treo (lỗi trong app, GC pause dài, người dùng bỏ đi khỏi `psql`) sẽ khiến mọi kết nối khác đang ghi chờ 5 giây rồi nhận `55P03`. Test `idle_writer_is_disconnected_and_releases_the_lock`:

1. client A giữ writer rồi im lặng;
2. client B INSERT, chờ khoảng 300 ms rồi thành công;
3. A nhận `25P03`, và dòng A chưa commit không tồn tại.

PostgreSQL có cùng cơ chế: `idle_in_transaction_session_timeout`.

## 7. Bảo mật: hiện trạng và việc còn thiếu

| Mặt | Hiện tại | Rủi ro | Kế hoạch |
|---|---|---|---|
| Xác thực | `--auth-file`: SCRAM-SHA-256 ([loopdb 12](12-scram-authentication.md)). Không có file: `trust`, và server **từ chối nghe ngoài loopback** | Chưa có phân quyền: đăng nhập được là toàn quyền | Quyền theo user |
| Mã hóa đường truyền | Từ chối TLS (`N`) | Nghe lén, sửa gói trên mạng | TLS ngay tại server hoặc qua proxy kết thúc TLS |
| Từ chối dịch vụ | Giới hạn độ dài message, giới hạn số kết nối, timeout khi giữ writer | Truy vấn nặng không giới hạn thời gian | `statement_timeout`, giới hạn bộ nhớ sort/aggregate |
| Injection | Driver dùng tham số `$n` (extended protocol): giá trị không bao giờ đi qua parser SQL | App ghép chuỗi SQL bằng tay | Back-office chỉ dùng PreparedStatement |
| Hủy truy vấn | `CancelRequest` bị bỏ qua | Không dừng được truy vấn chạy dài | Kiểm tra cờ hủy trong vòng lặp executor, khớp `BackendKeyData` |

## 8. Số đo

Máy: laptop Windows 11, NTFS, SSD, loopback TCP. Ngày 2026-12-02. Chạy lại: `py -3 tools/bench_wire.py --server target/release/loopdb-server`.

| Thao tác (qua wire, client Python) | Kết quả | Trong tiến trình (`--example bench_session`) |
|---|---|---|
| INSERT autocommit (mỗi commit 1 fsync) | ~1.030 commit/s (~970 µs) | ~1.100–1.200 µs/commit |
| INSERT trong một giao dịch | ~12.000 dòng/s (83 µs) | 17,6 µs/dòng |
| SELECT theo khóa chính | p50 86 µs, p99 438 µs | 27 µs |
| `count(*), sum()` quét 4.000 dòng | 2,1 ms | — |

**Cách đọc bảng:**

- **Autocommit bị chặn bởi fsync.** `FlushFileBuffers` trên SSD laptop mất khoảng 1 ms, và mọi thứ khác nhỏ hơn nhiều. Giảm số fsync bằng **group commit** (một fsync cho nhiều giao dịch của nhiều kết nối đang chờ; [loopdb 11](11-group-commit.md)), đã làm ở giai đoạn 5. Một client như trong bảng này không được lợi; nhiều client ghi song song thì có.
- **Khoảng cách wire so với trong tiến trình** (83 so với 17,6 µs) là vòng hỏi đáp TCP loopback cộng client Python (dựng chuỗi, phân tích message). Client JDBC với pipelining và batch sẽ thu hẹp khoảng này. Số đo JDBC là việc của giai đoạn 5.
- Các con số này không phải benchmark nghiêm túc: chưa khởi động nóng, một client, một máy. Phương pháp đo đầy đủ và so sánh với PostgreSQL/SQLite trên cùng máy là việc của giai đoạn 5.

## 9. Giới hạn đã biết

| Giới hạn | Hướng nâng cấp |
|---|---|
| `Execute` bỏ qua `max_rows` (không có `PortalSuspended`): luôn trả hết dòng | Giữ trạng thái quét trong portal; cần executor dạng iterator (doc 07 §6.2) |
| Không có `COPY`, `LISTEN/NOTIFY`, `CancelRequest` | Theo nhu cầu của giai đoạn 3 |
| Không có catalog `pg_catalog` / `information_schema` | Công cụ GUI (DBeaver) cần chúng; JDBC cơ bản thì không |
| Kiểu kết quả binary chỉ cho bigint/bool/text | Đủ cho ba kiểu hiện có |

## 10. Câu hỏi tự kiểm tra

1. Vì sao sau lỗi trong extended protocol, server phải bỏ qua message cho tới `Sync` thay vì xử lý tiếp?
2. JDBC gửi 5 message trong một gói TCP. `BufReader` giúp gì, và nếu không có nó thì bao nhiêu syscall `recv()`?
3. Mô tả kịch bản kẹt 40 ms do Nagle và delayed ACK. Vì sao `BufWriter` cộng `TCP_NODELAY` tránh được nó mà không sinh ra hàng loạt gói nhỏ?
4. Client đọc kết quả rất chậm. Chuỗi hệ quả từ bộ đệm gửi của socket tới kích thước WAL là gì?
5. So sánh: thread-per-connection của loopdb, process-per-connection của PostgreSQL, event loop của PgBouncer. Mỗi cái hợp với tải nào?
6. Vì sao chỉ đặt read timeout khi session **đang giữ writer**, mà không đặt cho mọi kết nối?
7. Điều gì ngăn một client ác ý làm server cấp phát 2 GiB chỉ bằng 5 byte?
