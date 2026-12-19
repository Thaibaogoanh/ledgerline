# ledger 04: Worker đăng nhập bằng mật khẩu, chỉ với quyền tối thiểu

[Mục lục tài liệu](../README.md) · [ledger 01](01-overview-and-flows.md) · [ledger 03: chaos test](03-chaos-testing.md) · [loopdb 12: SCRAM](../loopdb/12-scram-authentication.md) · [loopdb 13: phân quyền](../loopdb/13-privileges.md)

Code: [Ledger.grantWorker, ensureSchema](../../ledger/src/main/java/dev/ledgerline/ledger/Ledger.java), [Main](../../ledger/src/main/java/dev/ledgerline/Main.java), test [PrivilegesContract](../../ledger/src/test/java/dev/ledgerline/ledger/PrivilegesContract.java) (chạy trên [loopdb](../../ledger/src/test/java/dev/ledgerline/ledger/LoopDbPrivilegesTest.java) và [PostgreSQL](../../ledger/src/test/java/dev/ledgerline/ledger/PostgresPrivilegesTest.java)), [ChaosTest](../../ledger/src/test/java/dev/ledgerline/settlement/ChaosTest.java).

loopdb đã có đăng nhập ([loopdb 12](../loopdb/12-scram-authentication.md)) và phân quyền ([loopdb 13](../loopdb/13-privileges.md)). Bài này cho ledger, khách hàng thật của loopdb, dùng cả hai.

## 1. Dùng thế nào

```bash
loopdb-passwd users.auth ledger_owner --superuser < owner.pw
loopdb-passwd users.auth ledger_worker < worker.pw
loopdb-server --data ledger.db --auth-file users.auth

# một lần, bằng tài khoản chủ: tạo bảng và cấp quyền cho worker
PGUSER=ledger_owner PGPASSWORD="$(cat owner.pw)" \
  java -cp ... dev.ledgerline.Main migrate --db jdbc:postgresql://127.0.0.1:5433/ledger --grant-worker ledger_worker

# worker chạy lâu dài bằng tài khoản hạn chế
PGUSER=ledger_worker PGPASSWORD="$(cat worker.pw)" \
  java -cp ... dev.ledgerline.Main settle --bus loopmq://127.0.0.1:9092 --db jdbc:postgresql://127.0.0.1:5433/ledger
```

Tài khoản đọc từ `PGUSER`/`PGPASSWORD`, đúng hai biến mà `psql` và libpq dùng. URL có `password=` thì CLI **từ chối chạy**: dòng lệnh hiện trong danh sách tiến trình, ai trên máy cũng xem được (`ps aux`, Task Manager). Biến môi trường thì chỉ chủ tiến trình và root đọc được.

**Mật khẩu từ file: `PGPASSWORD_FILE`.** Đây là cách orchestrator đưa secret vào: loopkube, như Kubernetes, mount secret thành file trên tmpfs ([loopkube 05](../loopkube/05-services-secrets.md)).
- Biến môi trường nằm trong `/proc/<pid>/environ` suốt đời tiến trình. Mật khẩu đọc từ file thì chỉ có trong bộ nhớ.
- CLI lấy dòng đầu của file và bỏ ký tự xuống dòng (cả `\r\n`).
- Đặt cả `PGPASSWORD` lẫn `PGPASSWORD_FILE` là lỗi: không đoán bên nào thắng.
- File rỗng, hay lớn hơn 4096 byte, cũng là lỗi. Thông báo lỗi không bao giờ in nội dung file.

`CredentialsTest` kiểm các trường hợp đó.

Không đặt `PGUSER` thì mọi thứ chạy như trước, nên chế độ `trust` (demo trên máy, các test cũ) không cần đổi gì.

## 2. Worker được gì

```sql
GRANT SELECT, INSERT ON ledger_journal, ledger_postings TO ledger_worker;
GRANT SELECT, INSERT, UPDATE ON ledger_balances TO ledger_worker;
```

| Bảng | Worker cần | Vì sao | Không có |
|---|---|---|---|
| `ledger_journal` | `INSERT`, `SELECT` | ghi một dòng mỗi sự kiện (khóa idempotency); kiểm tra bất biến | `UPDATE`, `DELETE` |
| `ledger_postings` | `INSERT`, `SELECT` | các vế của bút toán kép | `UPDATE`, `DELETE` |
| `ledger_balances` | `INSERT`, `UPDATE`, `SELECT` | tạo dòng số dư lần đầu, cộng/trừ | `DELETE` |
| cả database | không gì | | `CREATE`, `DROP`, `GRANT` |

Hệ quả quan trọng nhất: **với worker, nhật ký là chỉ-thêm.** Worker bị chiếm quyền (lộ mật khẩu, bug, dependency độc) vẫn ghi được giao dịch giả, vì đó là việc của nó. Nhưng nó không sửa hay xóa được những gì đã ghi, nên dấu vết vẫn còn để đối soát. `ledger_balances` thì phải `UPDATE` được, nhưng nó chỉ là bản tổng hợp: `checkInvariants` so nó với tổng `ledger_postings`, nên sửa số dư mà không có bút toán đi kèm sẽ bị phát hiện.

`INSERT … ON CONFLICT DO NOTHING` (cổng idempotency) chỉ cần `INSERT` ở cả hai database. `DO UPDATE` thì cần thêm `UPDATE`, nhưng ledger không dùng.

## 3. `migrate` của worker

`settle`, `simulate`, `fund` trước đây luôn gọi `migrate()` (`CREATE TABLE IF NOT EXISTS`). Worker không có quyền `CREATE` nên giờ chúng gọi `ensureSchema()`: thử `migrate()`; nếu bị `42501` thì kiểm tra cả ba bảng đọc được (`SELECT 1 … LIMIT 1`) rồi chạy tiếp. Bảng thật sự chưa có thì lỗi `42P01` hiện ra, rõ ràng hơn một lỗi quyền.

Cả hai database kiểm tra quyền **trước** khi xét `IF NOT EXISTS`. PostgreSQL 17.12, chạy với role không có `CREATE`:

```
CREATE TABLE IF NOT EXISTS ledger_journal (a int)  → 42501 permission denied for schema public
CREATE TABLE IF NOT EXISTS no_such_table  (a int)  → 42501 permission denied for schema public
```

Cùng một câu trả lời cho bảng có và bảng không có, đúng như loopdb đã chọn ở [loopdb 13 §3](../loopdb/13-privileges.md), nay có PostgreSQL xác nhận.

## 4. Kiểm chứng

- **`PrivilegesContract`, viết một lần, chạy trên loopdb (SCRAM thật qua pgjdbc) và PostgreSQL 17.12.** Chủ chạy `migrate` và `grantWorker`. Worker gọi `ensureSchema`, nạp tiền, settle một giao dịch (lần hai ra `DUPLICATE`), và bất biến đúng. Sau đó 7 câu bị cấm đều phải ra `42501` ở **cả hai** database: sửa/xóa nhật ký, sửa/xóa bút toán, xóa số dư, `DROP TABLE`, `CREATE TABLE`. Cuối cùng chủ đọc lại số dư, không gì thay đổi.
- **Chỉ trên loopdb:** sai mật khẩu và không có mật khẩu đều bị từ chối. Test chấp nhận `28P01` (server từ chối) hoặc `08004` (pgjdbc tự báo thiếu mật khẩu trước khi gửi).
- **ChaosTest chạy với đăng nhập thật.** Worker JVM, bị `kill -9` liên tục, đăng nhập bằng `ledger_worker` qua `PGUSER`/`PGPASSWORD` sau mỗi lần khởi động lại; loopdb cũng bị kill và khởi động lại với `--auth-file`. Sổ cái vẫn khớp mô hình tới từng đơn vị.
- **Mutation 5/5 bị bắt:** worker được `DELETE` nhật ký, được `UPDATE` nhật ký, thiếu `UPDATE` trên số dư, `ensureSchema` không có đường lùi, worker được `ALL`.

Mật khẩu trong test sinh ngẫu nhiên mỗi lần chạy (`SecureRandom`), đưa cho `loopdb-passwd` qua stdin, và chỉ trao qua `ServerProcess.login`. Không có mật khẩu nào trong repo hay trên dòng lệnh.

## 5. Giới hạn

- Biến môi trường vẫn có thể lộ: trên Linux, root hoặc chính user đó đọc được `/proc/<pid>/environ`. Nơi lưu tốt hơn là file chỉ chủ đọc được (`~/.pgpass`) hoặc secret của orchestrator (Kubernetes Secret gắn dạng file).
- Ledger chưa yêu cầu SCRAM từ phía client. pgjdbc sẽ gửi mật khẩu cho bất kỳ server nào hỏi nó; server loopdb thật chỉ hỏi bằng SCRAM, nhưng một server giả có thể hỏi mật khẩu dạng rõ. psql thì có `require_auth=scram-sha-256` (CI dùng ở [loopdb 12](../loopdb/12-scram-authentication.md)).
- TLS nằm ở [loopdb-tls](../loopdb/15-tls.md) (`sslmode=verify-full&sslrootcert=…` trong URL JDBC). Không có nó, kẻ đứng giữa không lấy được mật khẩu nhưng đọc được dữ liệu.
- `scripts/demo-live.sh` vẫn chạy loopdb ở chế độ `trust` cho gọn.

## Câu hỏi tự kiểm tra

1. Vì sao worker được `UPDATE ledger_balances` mà vẫn không giấu được một giao dịch giả?
2. Nếu ledger dùng `ON CONFLICT DO UPDATE` cho nhật ký, worker cần thêm quyền gì, và mất đi tính chất nào?
3. Vì sao `ensureSchema` kiểm tra bằng `SELECT` thay vì nuốt luôn lỗi `42501`?
