# loopdb 12: Đăng nhập bằng SCRAM-SHA-256

[Mục lục tài liệu](../README.md) · [loopdb 08: giao thức PostgreSQL](08-pg-wire-protocol.md) · [loopdb 10: fuzzing](10-fuzzing.md)

Code: [auth.rs](../../loopdb/src/auth.rs), [crypto.rs](../../loopdb/src/crypto.rs), [pgwire.rs `authenticate`](../../loopdb/src/pgwire.rs), [loopdb-passwd](../../loopdb/src/bin/loopdb-passwd.rs).

## 1. Dùng thế nào

```bash
loopdb-passwd ./users.auth app < password.txt                 # tạo hoặc đổi mật khẩu
loopdb-server --data ./ledger.db --auth-file ./users.auth
psql "host=127.0.0.1 port=5433 user=app require_auth=scram-sha-256"
```

| Cấu hình | Kết quả |
|---|---|
| Không có `--auth-file`, nghe loopback | `trust`: ai kết nối được là vào được, như trước |
| Không có `--auth-file`, nghe địa chỉ khác | **Từ chối khởi động** |
| `--auth-file` thiếu, rỗng hoặc sai định dạng | **Từ chối khởi động**, không bao giờ lùi về `trust` |
| Có `--auth-file`, nghe địa chỉ khác | Chạy, kèm cảnh báo không có TLS; muốn TLS thì đặt [loopdb-tls](15-tls.md) phía trước |

Mật khẩu được đọc từ stdin. Tham số dòng lệnh thì người dùng khác trên máy xem được qua danh sách tiến trình, và shell lưu lại trong history.

## 2. Vì sao không gửi thẳng mật khẩu

| Cách | Nghe lén đường truyền | Lộ file tài khoản |
|---|---|---|
| Gửi mật khẩu rõ | Lấy được mật khẩu | Tùy cách lưu |
| MD5 của PostgreSQL cũ | Không dùng lại được, nhưng MD5 dò rất nhanh | Giá trị lưu **chính là** thứ dùng để đăng nhập |
| **SCRAM-SHA-256** | Không dùng lại được; dò offline phải trả giá PBKDF2 | Không đăng nhập thẳng được, phải dò ra mật khẩu trước |

SCRAM còn xác thực **hai chiều**: server cũng phải chứng minh nó có verifier, nên một server giả không qua mặt được client.

## 3. Giao thức

```
client                                                   server
  │── Startup (user=app) ───────────────────────────────►│
  │◄── R 10: "SCRAM-SHA-256" ────────────────────────────│
  │── p: n,,n=,r=<nonce C> ─────────────────────────────►│  tìm verifier
  │◄── R 11: r=<nonce C><nonce S>,s=<salt>,i=4096 ───────│
  │   PBKDF2(mật khẩu, salt, 4096)                       │
  │── p: c=biws,r=<C><S>,p=<proof> ─────────────────────►│  kiểm proof
  │◄── R 12: v=<chữ ký server> ──────────────────────────│
  │◄── R 0: AuthenticationOk ────────────────────────────│
```

```
SaltedPassword = PBKDF2(password, salt, i)
ClientKey      = HMAC(SaltedPassword, "Client Key")
StoredKey      = SHA256(ClientKey)                       ← server lưu
ServerKey      = HMAC(SaltedPassword, "Server Key")      ← server lưu
ClientProof    = ClientKey XOR HMAC(StoredKey, AuthMessage)
```

`AuthMessage` là toàn bộ cuộc trao đổi, gồm cả hai nonce. Server tính lại `HMAC(StoredKey, AuthMessage)`, XOR với proof để lấy `ClientKey`, rồi kiểm `SHA256(ClientKey) == StoredKey`. Biết `StoredKey` không suy ngược ra được `ClientKey`, vì SHA-256 là hàm một chiều.

Phần PBKDF2 đắt nằm ở **client**. Server chỉ tính vài phép HMAC, nên kẻ lạ không thể bắt server đốt CPU bằng cách đăng nhập liên tục.

File tài khoản dùng đúng định dạng `rolpassword` của PostgreSQL: `SCRAM-SHA-256$4096:<salt>$<StoredKey>:<ServerKey>`. Đã thử cả hai chiều với PostgreSQL 16: loopdb nhận verifier do PostgreSQL tạo, và ngược lại.

## 4. Những chi tiết bảo mật

- **Không lộ tài khoản nào tồn tại.** User lạ vẫn đi đủ các bước, với salt giả bằng `HMAC(khóa ngẫu nhiên của tiến trình, tên)`. Salt phải **cố định** giữa các lần thử: salt đổi mỗi lần sẽ tố cáo ngay đó là user giả. Khóa đổi khi server khởi động lại, nên ai so sánh được trước và sau khi khởi động lại vẫn phân biệt được. PostgreSQL tránh điều này bằng một khóa lưu trong cluster.
- **Nonce của server** gồm 18 byte ngẫu nhiên từ hệ điều hành (`/dev/urandom`, `BCryptGenRandom`). Nhờ đó bản ghi một lần đăng nhập cũ không phát lại được. Không lấy được số ngẫu nhiên thì từ chối đăng nhập.
- **So sánh không phụ thuộc thời gian** (`ct_eq`).
- **Giới hạn trước đăng nhập:** message tối đa 8 KiB thay vì 64 MiB, và toàn bộ khâu khởi tạo phải xong trong 10 giây. Hạn này tính **tổng**, không tính lại sau mỗi lần đọc; nếu không, client gửi nhỏ giọt từng byte sẽ giữ slot mãi. Trước đây một kết nối im lặng chiếm slot vô thời hạn.
- **Không lọt secret vào log:** các kiểu chứa khóa không có `Debug`, và lỗi đọc file chỉ nêu số dòng.

## 5. Kiểm chứng

| Lớp | Nội dung |
|---|---|
| Vector chuẩn | SHA-256 (FIPS 180-4), HMAC (RFC 4231), cả cuộc trao đổi mẫu của RFC 7677 |
| Qua socket ([login_tests.rs](../../loopdb/src/login_tests.rs)) | đúng/sai mật khẩu, mật khẩu cũ, user lạ, truy vấn khi chưa đăng nhập, input rác, giữ slot |
| Chương trình ([server_bin.rs](../../loopdb/tests/server_bin.rs)) | các cấu hình phải bị từ chối, `loopdb-passwd` |
| Client thật | pgjdbc 42.7.7 (23/23) và `psql` 16 ([smoke.sh](../../loopdb/tests/psql/smoke.sh)) |
| Mutation | 8/8 bị bắt, ví dụ: nhận mọi proof, bỏ kiểm nonce, hạn giờ tính lại theo từng lần đọc |

`psql` chạy với `require_auth=scram-sha-256`: chính client sẽ báo lỗi nếu server cho vào mà không hỏi mật khẩu.

## 6. Giới hạn

- **Bản thân loopdb không có TLS.** Nếu kết nối thẳng, mật khẩu an toàn trước kẻ nghe lén, nhưng câu SQL và kết quả vẫn đi dạng rõ, và kẻ đứng giữa có thể chèn lệnh sau khi đăng nhập xong. Đặt [loopdb-tls](15-tls.md) phía trước, và để loopdb chỉ nghe trên loopback.
- **Mật mã tự viết** để học và giữ đúng nguyên tắc không phụ thuộc thư viện. Nó đúng với vector chuẩn nhưng chưa được ai kiểm định độc lập. Sản phẩm thật nên dùng thư viện đã được kiểm định. Đây cũng là lý do **không** tự viết TLS.
- Phân quyền (ai được làm gì sau khi đăng nhập) ở [loopdb 13](13-privileges.md).
- **Chưa giới hạn số lần thử sai.** Chỉ có giới hạn số kết nối.
- **4.096 vòng PBKDF2** là mặc định của PostgreSQL, thấp so với khuyến nghị hiện nay cho mật khẩu do người đặt. Dùng mật khẩu ngẫu nhiên dài, hoặc tăng `--iterations`, với cái giá là mỗi lần kết nối chậm hơn ở phía client.
- Mật khẩu chỉ gồm ASCII in được, vì ký tự khác cần SASLprep (chuẩn hóa Unicode).
- File tài khoản chỉ đọc lúc khởi động. Trên Unix nó được tạo với quyền `0600`; trên Windows nó theo quyền của thư mục chứa.

## Câu hỏi tự kiểm tra

1. Kẻ trộm được file tài khoản có đăng nhập ngay được không? Với MD5 của PostgreSQL thì sao?
2. Vì sao salt của user không tồn tại phải giống nhau giữa các lần thử?
3. Bỏ nonce của server thì tấn công nào thành công?
4. Vì sao hạn giờ phải tính tổng thay vì tính theo từng lần đọc?
5. SCRAM bảo vệ được gì và không bảo vệ được gì khi không có TLS?
