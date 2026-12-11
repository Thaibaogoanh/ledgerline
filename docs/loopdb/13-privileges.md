# loopdb 13: Phân quyền theo user

[Mục lục tài liệu](../README.md) · [loopdb 12: đăng nhập SCRAM](12-scram-authentication.md) · [loopdb 07: tầng SQL](07-sql-layer.md)

Code: [authz.rs](../../loopdb/src/sql/authz.rs), [catalog.rs](../../loopdb/src/sql/catalog.rs) (owner, khóa grant), [session.rs `checked_plan`](../../loopdb/src/sql/session.rs), [auth.rs](../../loopdb/src/auth.rs) (cờ superuser), test [privileges.rs](../../loopdb/tests/privileges.rs).

[loopdb 12](12-scram-authentication.md) trả lời câu hỏi "bạn là ai". Trước bài này, trả lời xong là có toàn quyền: user đọc báo cáo cũng `DROP TABLE` được. Bài này trả lời câu hỏi thứ hai: "bạn được làm gì".

## 1. Dùng thế nào

```bash
loopdb-passwd ./users.auth admin --superuser < admin.pw    # superuser: làm được mọi thứ
loopdb-passwd ./users.auth app < app.pw                     # user thường: bắt đầu không có quyền gì
loopdb-passwd ./users.auth app --no-superuser < app.pw      # đổi mật khẩu và bỏ cờ superuser
```

```sql
-- đăng nhập là admin
GRANT CREATE ON DATABASE loopdb TO app;          -- app được tạo bảng
GRANT SELECT, INSERT ON accounts, entries TO app;
REVOKE INSERT ON entries FROM app;
GRANT ALL ON TABLE ledger TO app, auditor;
SHOW is_superuser;                               -- on / off
```

File tài khoản không có superuser nào vẫn chạy được, nhưng khi đó không ai cấp được quyền tạo bảng, nên server cảnh báo lúc khởi động. Không có `--auth-file` (chế độ `trust`, chỉ nghe loopback) thì người kết nối là superuser như trước: không ai chứng minh được mình là ai, nên phân quyền không có nghĩa.

## 2. Mô hình: theo PostgreSQL, bỏ bớt

| Ai | Được gì |
|---|---|
| Superuser (cờ trong file tài khoản) | Mọi thứ, không kiểm tra |
| Chủ bảng (người tạo bảng) | Mọi thứ trên bảng đó: đọc, ghi, `CREATE INDEX`, `DROP TABLE`, `GRANT` cho người khác |
| Người khác | Đúng những gì được grant: `SELECT`, `INSERT`, `UPDATE`, `DELETE` trên bảng; `CREATE` trên database |

Những gì PostgreSQL có mà loopdb **không** làm, và lý do:

| PostgreSQL | loopdb | Vì sao bỏ |
|---|---|---|
| Role lồng nhau, `INHERIT` | Chỉ user | Ledger chỉ cần vài tài khoản; role lồng nhau phải giải đồ thị mỗi lần kiểm tra |
| `PUBLIC` | Báo `0A000` | "Mọi người" dễ cấp nhầm; muốn mở thì liệt kê tên |
| `WITH GRANT OPTION` | Chỉ chủ bảng grant được | Chuỗi người cấp phức tạp khi revoke (`CASCADE`) |
| Quyền theo cột, row-level security | Không | Phạm vi |
| `ALTER TABLE OWNER` | Không | Chưa có `ALTER TABLE` |

## 3. Câu nào cần quyền gì

| Câu lệnh | Cần |
|---|---|
| `SELECT` | `SELECT` trên **mọi** bảng trong `FROM` và `JOIN` |
| `INSERT` | `INSERT`; thêm `SELECT` nếu có `RETURNING` |
| `UPDATE` | `UPDATE`; thêm `SELECT` nếu có `WHERE`, vế phải đọc cột, hoặc có `RETURNING` |
| `DELETE` | `DELETE`; thêm `SELECT` nếu có `WHERE` hoặc `RETURNING` |
| `EXPLAIN x` | Như `x` |
| `CREATE TABLE` | `CREATE` trên database, **kể cả** `IF NOT EXISTS` khi bảng đã có |
| `CREATE INDEX`, `DROP TABLE` | Là chủ bảng |
| `GRANT`/`REVOKE` trên bảng | Là chủ bảng |
| `GRANT`/`REVOKE` trên database | Superuser |

Hai dòng cần giải thích:

**Ghi mà có đọc thì phải có `SELECT`.** Chỉ có `UPDATE`, user vẫn hỏi được dữ liệu nếu `WHERE` được phép:

```sql
UPDATE salaries SET note = note WHERE name = 'bob' AND amount > 100000;
-- "UPDATE 1" hay "UPDATE 0" trả lời câu hỏi lương của bob có trên 100.000 không
```

Lặp lại với nhiều ngưỡng là đọc ra cả cột. PostgreSQL chặn đúng chỗ này, loopdb cũng vậy. `UPDATE t SET n = 0` (không `WHERE`, vế phải là hằng) không đọc gì, nên chỉ cần `UPDATE`.

**`IF NOT EXISTS` vẫn kiểm tra.** Nếu bảng đã có mà bỏ qua kiểm tra, user không có quyền tạo sẽ thấy `CREATE TABLE IF NOT EXISTS x` thành công hay `42501`, tức là dò được bảng nào tồn tại.

PostgreSQL 17 làm y hệt: role không có `CREATE` nhận `42501 permission denied for schema public` cho cả bảng có lẫn bảng không có ([ledger 04 §3](../ledger/04-least-privilege.md)).

Ngược lại, bảng **không** tồn tại thì bỏ qua kiểm tra để planner báo `42P01`. PostgreSQL cũng báo bảng không tồn tại trước khi báo thiếu quyền. Tên bảng thì `pg_catalog` của PostgreSQL vẫn cho xem, nên đây không phải chỗ rò mới.

## 4. Lưu ở đâu: trong catalog, nên có giao dịch

Grant là các khóa trong cùng B+tree catalog với định nghĩa bảng:

```
"t\0" + tên bảng                       → TableDef (phiên bản 2: có owner)
"p\0" + len(bảng) u16 + bảng + user    → 1 byte quyền (bit SELECT=1 INSERT=2 UPDATE=4 DELETE=8)
"d\0" + user                           → 1 byte quyền database (bit CREATE=16)
```

Hệ quả, không cần viết thêm dòng nào:

- `BEGIN; GRANT …; ROLLBACK` không để lại gì. Grant đi qua WAL như mọi thay đổi khác, nên sống qua crash và mất điện (đã có [mô phỏng mất điện](09-power-loss.md) cho catalog).
- Câu lệnh kiểm tra quyền **trong cùng snapshot** với lúc chạy. Không có khe hở "kiểm tra xong, chạy sau" để một `REVOKE` lọt vào giữa.

**Vì sao có độ dài tên bảng trong khóa.** Không có nó, khóa của bảng `t` user `1alice` và bảng `t1` user `alice` đều là `"p\0t1alice"`: grant cho người này thành grant cho người kia. Test `names_cannot_borrow_each_others_grants` giữ đúng cặp tên đó. Dùng ký tự phân cách cũng được, nhưng phải cấm ký tự đó trong tên, còn độ dài thì không cấm gì.

**`DROP TABLE` xóa grant của bảng** (quét khoảng `prefix … prefix+0xFF`; tên user là UTF-8 nên không có byte `0xFF`). Không xóa thì bảng mới cùng tên sẽ kế thừa danh sách người đọc của bảng cũ.

**Định dạng cũ vẫn mở được.** `TableDef` phiên bản 1 (trước bài này) đọc ra owner rỗng, tức là không user thường nào là chủ; superuser vẫn làm được mọi thứ và grant lại được. Test `version_1_entries_decode_without_owner` dựng byte phiên bản 1 bằng tay.

## 5. Kiểm tra ở đâu trong luồng chạy

```
parse → authz::check (trong giao dịch) → plan → execute
```

Kiểm tra **trước** planner: câu bị từ chối không biết được gì từ planner, kể cả tên cột có tồn tại hay không. Câu `Describe` của extended protocol (JDBC gọi trước khi chạy) cũng kiểm tra, vì nó trả về danh sách cột.

Câu bị từ chối trong `BEGIN … COMMIT` làm hỏng giao dịch (`25P02` cho các câu sau) như mọi lỗi khác, giống PostgreSQL.

Danh tính lấy từ lúc đăng nhập: `pgwire` xác thực xong mới dựng `Identity { name, superuser }` từ file tài khoản và gắn vào session. `GRANT … TO` một user không có trong file tài khoản báo `42704`, để tránh gõ nhầm tên rồi tưởng đã cấp quyền.

| Mã | Khi nào |
|---|---|
| `42501` | Thiếu quyền, không phải chủ bảng |
| `42704` | `GRANT` cho user không tồn tại |
| `0LP01` | Quyền không hợp với đối tượng (`GRANT CREATE ON TABLE`, `GRANT SELECT ON DATABASE`) |
| `0A000` | `PUBLIC`, `EXPLAIN GRANT` |

## 6. Kiểm chứng

- 12 test ở mức session ([privileges.rs](../../loopdb/tests/privileges.rs)): từng câu lệnh ở bảng trên, revoke, grant trong giao dịch rollback, drop rồi tạo lại, cặp tên `t`/`1alice`, mở lại database vẫn giữ owner và grant.
- 2 test qua TCP thật ([login_tests.rs](../../loopdb/src/login_tests.rs)): quyền theo đúng người đăng nhập; `is_superuser` báo đúng trong `ParameterStatus` và `SHOW`.
- `psql` 16 thật trong CI ([smoke.sh](../../loopdb/tests/psql/smoke.sh)): user `reader` không có grant bị `42501`, được `GRANT SELECT` thì đọc được, vẫn không `DELETE` được.
- Mutation: **18/18 bị bắt.** Mỗi đột biến bỏ một luật ở trên: bỏ đường tắt superuser, chủ bảng mất quyền ngầm, không kiểm tra bảng trong `JOIN`, `UPDATE`/`DELETE` có `WHERE` không cần `SELECT`, bỏ qua `RETURNING`, `EXPLAIN` không kiểm tra, không kiểm tra `CREATE TABLE`/`GRANT`/chủ bảng, `GRANT ON DATABASE` cho user thường, `REVOKE` thành cộng thêm, không ghi người tạo làm chủ, `DROP TABLE` giữ grant, bỏ độ dài tên bảng khỏi khóa, chấp nhận user không tồn tại.

  Hai lỗi của chính bộ chạy mutation đáng nhớ. (1) Lần đầu chỉ bắt 5/18, vì bộ lọc tên test `-- privileges …` áp cho cả hai binary nên phần lớn test trong `privileges.rs` không chạy: giờ baseline phải báo đủ số test. (2) Chép lại source bằng `copytree` giữ nguyên mtime cũ, cargo tưởng binary của đột biến trước còn mới nên không build lại, và baseline đỏ: phải chép với mtime mới.

## 7. Giới hạn

- **Chưa có TLS** ([loopdb 12](12-scram-authentication.md)): kẻ đứng giữa vẫn chèn được lệnh vào phiên của superuser.
- Cờ superuser nằm trong file tài khoản, chỉ đọc lúc khởi động: đổi cờ phải khởi động lại server. Grant thì có hiệu lực ngay ở câu lệnh kế tiếp.
- Xóa user khỏi file tài khoản không xóa grant của họ; tạo lại user cùng tên sẽ có lại các grant đó. PostgreSQL bắt `DROP ROLE` phải gỡ hết quyền trước.
- Không có cách xem grant (`\dp`, `information_schema.table_privileges`).
- Bảng tạo trước bài này không có chủ: chỉ superuser quản lý được.

## Câu hỏi tự kiểm tra

1. User chỉ có `UPDATE` trên `salaries`. Câu nào trong hai câu `UPDATE salaries SET bonus = 0` và `UPDATE salaries SET bonus = salary / 10` chạy được, và vì sao?
2. Nếu grant lưu ở file riêng thay vì trong catalog, cần thêm gì để `BEGIN; GRANT; ROLLBACK` đúng?
3. Vì sao `DROP TABLE` phải xóa grant, trong khi xóa user không xóa?
