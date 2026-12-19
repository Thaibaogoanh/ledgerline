# loopdb 15: TLS bằng sidecar `loopdb-tls` (Go, chỉ thư viện chuẩn)

[Mục lục tài liệu](../README.md) · [loopdb 08: giao thức PostgreSQL](08-pg-wire-protocol.md) · [loopdb 12: SCRAM](12-scram-authentication.md) · [ledger 04: quyền tối thiểu](../ledger/04-least-privilege.md)

Code: [proxy.go](../../loopdb/tls-proxy/proxy.go), [main.go](../../loopdb/tls-proxy/main.go), test [proxy_test.go](../../loopdb/tls-proxy/proxy_test.go), [tls_smoke.sh](../../loopdb/tests/psql/tls_smoke.sh) (psql và pgjdbc thật).

## 1. Dùng thế nào

```bash
loopdb-server --data ledger.db --auth-file users.auth --listen 127.0.0.1:5433   # chỉ loopback
loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert server.crt --key server.key
psql "host=db.example port=5432 sslmode=verify-full sslrootcert=ca.crt user=app"
# pgjdbc: jdbc:postgresql://db.example:5432/ledger?sslmode=verify-full&sslrootcert=ca.crt
```

`loopdb-tls` **từ chối khởi động** nếu loopdb phía sau cho vào không cần mật khẩu (không có `--auth-file`). Lúc khởi động, nó đăng nhập thử bằng một user bịa ra: server trả `AuthenticationOk` nghĩa là đang ở chế độ `trust`. loopdb chỉ cho `trust` nghe trên loopback chính vì ai tới được là vào được; một proxy chuyển tiếp từ mạng vào loopback sẽ phá đúng giới hạn đó.

### 1.1 Chạy chung một container: `loopdb-tls ... -- loopdb-server ...`

```bash
loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert server.crt --key server.key -- \
    loopdb-server --data /data/ledger.db --auth-file /secrets/users.auth --listen 127.0.0.1:5433
```

Sau `--` là lệnh chạy loopdb. `loopdb-tls` tự khởi động lệnh đó, chờ nó trả lời (tối đa `--backend-wait`, mặc định 30 s), kiểm nó đòi mật khẩu, rồi mới mở cổng TLS. Thêm chế độ này cho Ledgerline chạy trên loopkube ([mốc C1](../ops/00-plan-loopbox-loopkube.md)). Pod của loopkube chỉ có một container, còn Kubernetes đặt sidecar thành container thứ hai cùng network namespace. Chạy cả hai trong một container thì chặng dạng rõ từ proxy tới loopdb nằm trên loopback **riêng của container**: pod khác, hay tiến trình trên node, không chạm được loopdb mà không qua TLS.

Hai tiến trình sống và chết cùng nhau:

| Chuyện xảy ra | Kết quả |
|---|---|
| loopdb thoát hay bị `kill -9` | `loopdb-tls` thoát với mã của loopdb (`128+N` nếu chết vì tín hiệu N; thoát mã 0 cũng tính là hỏng, thành 1). Container hỏng, orchestrator khởi động lại cả hai |
| `loopdb-tls` nhận SIGTERM | gửi SIGTERM cho loopdb, chờ tối đa 10 s rồi mới SIGKILL. loopdb kịp đóng WAL gọn gàng |
| `loopdb-tls` bị `kill -9` | kernel gửi SIGKILL cho loopdb (`PR_SET_PDEATHSIG`). loopdb không bao giờ chạy mà thiếu proxy |
| loopdb chết khi đang khởi động | chờ kết thúc ngay, không đợi hết `--backend-wait` |

`PR_SET_PDEATHSIG` có một bẫy: tín hiệu được gửi khi **luồng** đã `fork` thoát, không phải khi cả tiến trình thoát. Runtime của Go có thể bỏ một luồng hệ điều hành bất kỳ lúc nào. Vì vậy `loopdb-tls` khóa goroutine chính vào luồng chính (`runtime.LockOSThread`) trước khi `fork`; luồng đó sống tới khi tiến trình kết thúc.

Test `TestBinaryFollowsItsBackend` (Linux) chạy binary thật theo cả hai chiều: `kill -9` loopdb thì `loopdb-tls` thoát mã 137 trong vòng vài trăm ms; `kill -9` `loopdb-tls` thì loopdb chết theo. `TestStopAsksTheChildFirst` kiểm loopdb nhận SIGTERM trước, và `TestChildThatDiesEndsTheWait` kiểm việc chờ kết thúc ngay khi loopdb chết.

## 2. Ba lựa chọn, vì sao chọn sidecar

[loopdb 12](12-scram-authentication.md) đã chốt: **không tự viết TLS.** Mật mã tự viết cho SCRAM là để học; TLS thì quá lớn và quá dễ sai (padding oracle, timing, máy trạng thái handshake). Còn lại ba cách:

| Cách | Vấn đề |
|---|---|
| stunnel, HAProxy, nginx làm TLS | Không chạy với client thông thường. TLS của PostgreSQL **không** bắt đầu ngay từ byte đầu: client gửi `SSLRequest` (8 byte, dạng rõ), server trả `S`, **rồi** mới bắt tay TLS. Proxy TLS thông thường đọc 8 byte đó như một ClientHello hỏng. Chỉ client PostgreSQL 17 với `sslnegotiation=direct` mới bắt đầu TLS ngay, và chế độ đó đòi ALPN `postgresql`. |
| Thêm thư viện TLS (rustls) vào loopdb | Phá nguyên tắc loopdb không phụ thuộc gì (máy này còn không tải được từ crates.io). |
| **Sidecar tự viết, mật mã của thư viện chuẩn Go** | Phải viết phần "keo" giao thức, khoảng 250 dòng. Đổi lại: chạy với mọi client, `crypto/tls` đã được kiểm định, không thêm dependency nào. |

pgbouncer cũng nói được `SSLRequest`, nhưng nó là connection pooler có xác thực riêng: phải dạy nó SCRAM của loopdb, và nó thêm cả một tầng pooling không ai cần.

## 3. Thương lượng: phần duy nhất tự viết

```
client                       loopdb-tls                          loopdb-server
  │── SSLRequest (8 B) ────────►│
  │◄── 'S' ─────────────────────│
  │══ TLS handshake ═══════════►│  crypto/tls, TLS ≥ 1.2, ALPN postgresql
  │══ StartupMessage (mã hóa) ═►│── kết nối TCP loopback ─────────────►│
  │══ SCRAM, câu lệnh … ═══════►│── chuyển nguyên văn, hai chiều ─────►│
```

Byte (hoặc 8 byte) đầu tiên quyết định nhánh:

| Client gửi | loopdb-tls làm |
|---|---|
| `SSLRequest` | trả `S`, bắt tay TLS, rồi chuyển tiếp |
| byte `0x16` (bản ghi TLS handshake): PostgreSQL 17 `sslnegotiation=direct` | bắt tay ngay; **bắt buộc** ALPN `postgresql`, không có thì cúp |
| `GSSENCRequest` | trả `N` (không hỗ trợ GSS), chờ yêu cầu kế tiếp |
| `CancelRequest` (16 B) | chuyển nguyên văn tới loopdb, như PostgreSQL (lệnh hủy luôn đi dạng rõ, chỉ chứa pid và khóa ngẫu nhiên) |
| `StartupMessage` dạng rõ | `FATAL 28000 connections must use TLS`, **trước** bước mật khẩu, nên không có thông tin đăng nhập nào đi dạng rõ |

**Chống chèn byte trước handshake (CVE-2021-23214).** Lỗi đó của PostgreSQL: kẻ đứng giữa gửi `SSLRequest` kèm luôn vài lệnh dạng rõ; server đọc qua bộ đệm nên ôm luôn các lệnh đó, rồi sau handshake xử lý chúng như thể đến từ client đã mã hóa. `loopdb-tls` đọc `SSLRequest` thẳng từ socket, không qua bộ đệm. Byte bị chèn trở thành phần đầu của "handshake TLS" và làm nó hỏng. Sau handshake, chỉ `tls.Conn` được đọc, nên không có đường nào cho byte dạng rõ lọt sang loopdb. Test `TestBytesInjectedBeforeTheHandshakeAreNotRelayed` gửi `SSLRequest` + `Q…DROP TABLE` trong cùng một lần ghi và kiểm tra loopdb không nhận được kết nối nào.

**ALPN cho TLS trực tiếp.** Không có ALPN, một phiên TLS dành cho giao thức khác (ví dụ HTTPS cùng chứng chỉ) có thể bị chuyển hướng vào cổng này. PostgreSQL 17 đăng ký tên `postgresql` và bắt buộc nó ở chế độ direct; `loopdb-tls` cũng vậy. Ở đường `SSLRequest`, ALPN là tùy chọn vì client cũ không gửi.

**Từ chối mà client vẫn đọc được lý do.** Lần đầu, test "plaintext bị từ chối" đỏ trên Windows: proxy mới đọc 8 byte đầu của StartupMessage đã gửi lỗi rồi đóng socket. Đóng socket khi còn dữ liệu chưa đọc thì TCP gửi **RST**, và Windows bỏ luôn những byte client chưa kịp đọc. Client thấy "connection reset" thay vì "must use TLS". Giờ `refuse()` đọc nốt phần đã tới, gửi lỗi, đóng một chiều (`CloseWrite`), rồi chờ ngắn để client tự đóng.

**Giới hạn tài nguyên.** Hạn 10 giây từ lúc accept đến khi TLS xong, nên client im lặng hoặc bắt tay nửa chừng không giữ slot. Tối đa 256 kết nối; quá thì trả `53300` **trước** khi làm TLS, nên một trận flood không tốn phép tính handshake nào. Sau khi TLS xong, hạn giờ đăng nhập do loopdb lo ([loopdb 12](12-scram-authentication.md)).

## 4. Hệ quả: SCRAM không gắn được vào TLS

SCRAM-SHA-256-**PLUS** gắn bước xác thực vào phiên TLS (channel binding): kẻ đứng giữa có chứng chỉ hợp lệ khác cũng không chuyển tiếp được phiên đăng nhập. Ở đây TLS kết thúc tại `loopdb-tls`, còn SCRAM do loopdb xử lý, nên loopdb không biết phiên TLS nào để gắn. Client đặt `channel_binding=require` sẽ bị từ chối; smoke test kiểm tra đúng điều đó. Bảo vệ thay thế là `sslmode=verify-full`: client kiểm tra chứng chỉ, nên kẻ đứng giữa không có khóa riêng của server thì không đứng giữa được.

## 5. Kiểm chứng

**Unit test Go** (`go test -race`), mỗi nhánh một test:

- `SSLRequest` rồi TLS 1.3, chuyển tiếp hai chiều;
- TLS 1.1 bị từ chối;
- plaintext → `28000`, loopdb không nhận kết nối nào;
- byte chèn trước handshake không lọt qua;
- `GSSENCRequest` → `N` rồi TLS;
- TLS trực tiếp: có ALPN thì chạy, không ALPN thì cúp, ALPN `h2` thì hỏng ngay khi bắt tay;
- `CancelRequest` chuyển nguyên văn;
- client im lặng bị cúp đúng hạn;
- quá giới hạn → `53300`;
- phát hiện backend `trust`.

**Mutation: 8/8 bị bắt.** Các đột biến:

- chuyển tiếp plaintext;
- bỏ kiểm tra ALPN;
- bỏ hạn giờ handshake;
- bỏ giới hạn kết nối;
- trả `S` cho GSSENC;
- bỏ lệnh hủy;
- đảo kết quả dò `trust`;
- `refuse` đóng ngay (RST).

Hai đột biến không tính:

- **`MinVersion` hạ xuống TLS 1.0:** từ Go 1.22, server mặc định đã từ chối TLS dưới 1.2, nên đây là đột biến tương đương. Dòng `MinVersion` chỉ phòng hờ trường hợp mặc định đổi.
- **"đọc qua bộ đệm":** đột biến tôi viết không thật sự đệm byte nào.

**Client thật**, [tls_smoke.sh](../../loopdb/tests/psql/tls_smoke.sh). CA và chứng chỉ sinh mới mỗi lần chạy bằng `openssl`, không có khóa nào trong repo.

| Kiểm tra | psql | pgjdbc 42.7.7 |
|---|---|---|
| `verify-full`, truy vấn, ghi, đọc Unicode | ✓ | ✓ (23 kiểm tra của JdbcSmoke) |
| phiên thật sự mã hóa (`\conninfo`: `SSL connection (protocol: TLSv1.3`) | ✓ | (`verify-full` không cho chạy dạng rõ) |
| `sslmode=disable` bị từ chối | ✓ | |
| chứng chỉ do CA khác ký bị từ chối | ✓ | ✓ (`PKIX`) |
| sai mật khẩu bị từ chối (qua TLS) | ✓ | |
| `channel_binding=require` bị từ chối | ✓ | |
| `sslnegotiation=direct` | ✓ psql 17.12 trên máy; CI có psql 16 nên bỏ qua bước này, unit test Go phủ nhánh direct | |
| proxy không chịu đứng trước loopdb `trust` | ✓ | |

## 6. Giới hạn

- **Không có channel binding** (§4).
- Chứng chỉ chỉ đọc lúc khởi động: đổi chứng chỉ phải khởi động lại `loopdb-tls`. Kết nối đang mở bị cắt, và client phải tự kết nối lại (ledger đã làm việc đó).
- Không có xác thực bằng chứng chỉ client (mTLS, `clientcert=verify-full` của PostgreSQL).
- Với loopdb, mọi kết nối đều đến từ `127.0.0.1`, nên địa chỉ thật của client chỉ có trong log của `loopdb-tls`. PostgreSQL ghi địa chỉ client vào `pg_stat_activity`; muốn vậy phải chuyển địa chỉ qua (ví dụ PROXY protocol), và loopdb hiện không có chỗ dùng nó.
- Thêm một tiến trình phải giám sát, và mỗi lần đi qua thêm một chặng loopback (vài chục µs, chưa đo riêng).

## Câu hỏi tự kiểm tra

1. Vì sao stunnel đứng trước loopdb không chạy được với `psql "sslmode=require"`, nhưng lại chạy được với `sslnegotiation=direct`, nếu stunnel hỗ trợ ALPN?
2. Byte bị chèn sau `SSLRequest` sẽ đi đâu nếu proxy đọc header bằng `bufio.Reader` rồi đưa chính reader đó cho `tls.Server`? Còn nếu sau handshake proxy lại đọc từ reader đó?
3. `verify-full` thay được bao nhiêu phần vai trò của channel binding, và không thay được phần nào?
