# loopkube 01: API server, trạng thái nằm trong loopdb

[Mục lục tài liệu](../README.md) · [loopdb 13: phân quyền](../loopdb/13-privileges.md) · [loopbox 06](../loopbox/06-network.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- client pgwire: [conn.go](../../loopkube/internal/pg/conn.go), [scram.go](../../loopkube/internal/pg/scram.go);
- kho trạng thái: [store.go](../../loopkube/internal/store/store.go);
- REST: [server.go](../../loopkube/internal/apiserver/server.go), [types.go](../../loopkube/internal/api/types.go);
- binary: [cmd/loopkube-apiserver](../../loopkube/cmd/loopkube-apiserver/main.go).

Test: [pg_test.go](../../loopkube/internal/pg/pg_test.go), [store_test.go](../../loopkube/internal/store/store_test.go), [server_test.go](../../loopkube/internal/apiserver/server_test.go), [main_test.go](../../loopkube/cmd/loopkube-apiserver/main_test.go).

Kubernetes có một nguyên tắc: **mọi thành phần chỉ nói chuyện với API server, và API server là nơi duy nhất đọc ghi trạng thái**. Scheduler, controller, kubelet không gọi nhau. Mỗi bên đọc trạng thái mong muốn qua API, làm việc của mình, rồi ghi kết quả lại. Bài này dựng nền đó cho loopkube. Khác Kubernetes ở chỗ trạng thái không nằm trong etcd mà nằm trong **loopdb**, cơ sở dữ liệu tự viết từ giai đoạn trước.

loopkube viết bằng Go và chỉ dùng thư viện chuẩn, kể cả client PostgreSQL.

## 1. Dùng thế nào

```bash
# Một lần: tạo bảng (bằng tài khoản quản trị) và cấp quyền cho tài khoản API.
printf '%s\n' "$ADMIN_PW" | loopkube-apiserver migrate \
    --db 127.0.0.1:5433 --admin-user admin --admin-password-file - --api-user kube

# Chạy. --db-ca bật TLS tới loopdb-tls và kiểm chứng chỉ theo CA đó.
# Từ B6, phía client cũng là TLS: chứng chỉ, khóa và token do `init` tạo
# (xem loopkube 06).
loopkube-apiserver serve --db 127.0.0.1:5434 --db-ca ca.pem \
    --db-user kube --db-password-file /run/secrets/kube-pw --listen 127.0.0.1:6443 \
    --tls-cert cluster/apiserver.pem --tls-key cluster/apiserver-key.pem --tokens-file cluster/tokens

loopctl --api https://127.0.0.1:6443 --ca cluster/ca.pem --token-file cluster/token-admin \
    apply -f web.json
curl --cacert cluster/ca.pem -H "Authorization: Bearer $(cat cluster/token-admin)" \
    'https://127.0.0.1:6443/api/v1/watch/pods?resourceVersion=1&timeoutSeconds=30'
```

Mật khẩu chỉ đọc từ file hoặc stdin. Không có cờ `--db-password`, và test kiểm điều đó: một tham số dòng lệnh thì mọi user trên máy đều đọc được qua `/proc/<pid>/cmdline`.

| Đường dẫn | Việc |
|---|---|
| `GET /api/v1/{plural}` | list mọi namespace |
| `GET/POST /api/v1/namespaces/{ns}/{plural}` | list, tạo |
| `GET/PUT/DELETE …/{plural}/{name}` | đọc, sửa (phải kèm `resourceVersion`), xóa (`?resourceVersion=` tùy chọn) |
| `PUT …/{name}/status` | chỉ sửa `status` |
| `POST /api/v1/namespaces/{ns}/pods/{name}/binding` | gán pod cho node, chỉ một lần |
| `GET /api/v1/watch/{plural}?resourceVersion=N` | long-poll các thay đổi sau N |

Loại đối tượng: Node (không thuộc namespace), Pod, ReplicaSet, StatefulSet, Service, Endpoints, Secret. Mỗi đối tượng có `metadata` (`name`, `namespace`, `uid`, `resourceVersion`, `generation`, nhãn, `ownerReferences`), rồi `spec` và `status` tách riêng.

Lỗi luôn là JSON `{"code","reason","message"}`:

| Mã | Khi nào |
|---|---|
| 400 | body không phải đúng một giá trị JSON, có trường lạ, `resourceVersion` của watch sai dạng |
| 404 | không có đối tượng, loại lạ, sai phạm vi (pod không có namespace, node có namespace) |
| 409 | đã tồn tại; `resourceVersion` đã cũ; pod đã được bind |
| 410 | watch từ một version đã bị compact: phải list lại |
| 413 | body quá 1 MiB |
| 422 | tên không hợp lệ, tên hay namespace trong body khác URL, version ở tương lai |
| 503 | loopdb không trả lời |

## 2. Client pgwire tự viết

Go không có client PostgreSQL trong thư viện chuẩn, nên loopkube tự viết khoảng 600 dòng. Chỉ có những gì API server cần:
- **startup và SCRAM-SHA-256** (RFC 5802/7677). Client kiểm chữ ký của server ở bước cuối, nên một server giả không biết mật khẩu sẽ bị phát hiện. Số vòng PBKDF2 dưới 4096 bị từ chối, vì server giả có thể đưa số vòng nhỏ để bẻ mật khẩu nhanh hơn. Cleartext và MD5 bị từ chối hẳn. Nếu client có mật khẩu mà server cho vào thẳng (trust), client cũng từ chối: server đó chưa chứng minh nó là server thật.
- **TLS qua loopdb-tls**: gửi `SSLRequest`, nhận `'S'`, rồi bắt tay TLS 1.3 với CA đã cho. Nếu có byte nào nằm sẵn trong bộ đệm sau chữ `'S'`, client từ chối: đó là cách tấn công chèn plaintext trước TLS (CVE-2021-23222 của libpq). Server trả `'N'` thì client dừng, không lùi về plaintext.
- **extended query**: Parse/Bind/Describe/Execute/Sync gửi trong một lần ghi. Tham số đi riêng khỏi câu SQL nên không thể có SQL injection, kể cả với chuỗi chứa `'`, `;` hay `$1`.
- message quá 64 MiB bị từ chối, để server không bắt client cấp phát tùy ý.

## 3. Kho trạng thái: bộ đếm, object và event ghi cùng một giao dịch

loopdb chỉ có BIGINT, TEXT, BOOLEAN. Thế là đủ:

```
kube_counter  id 1 = resourceVersion lớn nhất đã cấp
              id 2 = event tới version này đã bị compact
kube_objects  key "plural/namespace/name", kind, namespace, rv, body (JSON)
kube_events   rv, plural, namespace, type (ADDED/MODIFIED/DELETED), body
```

Mọi lần ghi có cùng một hình dạng:

```sql
BEGIN;
UPDATE kube_counter SET rv = rv + 1 WHERE id = 1 RETURNING rv;   -- lấy version mới
-- đọc object, kiểm resourceVersion, rồi INSERT/UPDATE/DELETE kube_objects
INSERT INTO kube_events VALUES (rv, ...);
COMMIT;
```

Ba điều suy ra từ hình dạng này:

1. **Câu đầu tiên là một lệnh ghi.** loopdb chỉ có một writer và cách ly serializable. Giao dịch nào ghi ngay từ câu đầu thì lấy được chỗ writer luôn, nên các lần ghi chạy nối tiếp nhau và không bao giờ gặp lỗi `40001`. Hai PUT cùng `resourceVersion` vì vậy cũng chạy lần lượt: bên sau thấy version đã đổi và nhận `409`. Không cần khóa trong Go, không cần retry.
2. **Version tăng đúng một mỗi lần ghi và không có lỗ hổng.** Giao dịch rollback thì phần tăng bộ đếm cũng rollback theo.
3. **Object và event không bao giờ lệch nhau.** List đọc `counter` và `kube_objects` trong cùng một snapshot, rồi trả về version đó. Watch từ version đó đọc `kube_events WHERE rv > N`. Mọi thay đổi có version ≤ N đã nằm trong list, mọi thay đổi > N nằm trong event. Không mất, không lặp.

Các trường do server quản lý (`uid`, `resourceVersion`, `generation`, `creationTimestamp`) luôn do server đặt, client gửi giá trị nào cũng bị bỏ qua. `generation` chỉ tăng khi `spec` đổi. PUT vào `/status` chỉ đổi `status`, còn PUT thường thì giữ nguyên `status`. Nhờ tách như vậy, controller (ghi status) và người dùng (ghi spec) không ghi đè lên nhau. Controller cũng so được `generation` với `status.observedGeneration` để biết status của mình đã theo kịp spec mới nhất chưa.

`/binding` chỉ đặt `spec.nodeName` khi trường này còn trống. Hai scheduler cùng bind một pod thì đúng một bên thắng, bên còn lại nhận `409`. B3 dựa vào điều này.

## 4. Watch bằng long-poll

`GET /watch/pods?resourceVersion=N&timeoutSeconds=T` trả ngay các event sau N nếu đã có (tối đa 500 một lần). Nếu chưa có, request chờ tới T giây (tối đa 60). Câu trả lời luôn kèm `resourceVersion` để lần gọi sau đi tiếp từ đó.

API server được đánh thức theo hai cách:
- **commit của chính nó** đóng một channel broadcast, nên mọi watch đang chờ dậy ngay (test đo dưới 900 ms, thực tế vài ms);
- **một timer 1 giây** bắt được các lần ghi của API server *khác* trên cùng database. Chạy nhiều API server không cần chúng nói chuyện với nhau: loopdb là nguồn sự thật duy nhất.

Event cũ được compact định kỳ: giữ `--retain` event mới nhất (mặc định 100.000) và ghi mốc vào `counter id 2`. Watcher bị tụt sau mốc đó nhận `410 Gone`, list lại rồi watch từ version của list. Kubernetes làm đúng như vậy với etcd.

## 5. Chỉ trả lời khi database trả lời

API server không có cache. Mọi GET đọc thẳng từ loopdb, nên khi loopdb chết câu trả lời là `503` chứ không phải dữ liệu cũ. Trả dữ liệu cũ nguy hiểm hơn không trả gì: scheduler có thể bind pod vào một node đã đầy, controller có thể tạo pod thừa. Message của `503` cố ý chung chung. Lỗi gốc (có địa chỉ IP, có thể có dữ liệu) chỉ ghi vào log của server.

Nếu câu trả lời của `COMMIT` bị mất giữa đường thì không biết lần ghi đã xảy ra hay chưa. Client nhận `503` và phải đọc lại. Server không đoán.

Connection pool tự lành: kết nối hỏng bị bỏ, lần sau mở kết nối mới. Kết nối nào trả về pool mà còn giữ giao dịch dở thì bị `ROLLBACK` trước.

## 6. Quyền tối thiểu

`migrate` chạy bằng tài khoản quản trị, nên các bảng thuộc về tài khoản đó. Tài khoản `kube` của API server chỉ được `SELECT, INSERT, UPDATE, DELETE` trên đúng ba bảng của nó (dùng lại [loopdb 13](../loopdb/13-privileges.md)). Test xác nhận tài khoản này nhận `42501` khi `DROP TABLE kube_events`, khi đọc hay ghi một bảng khác, khi `CREATE TABLE`, và khi `GRANT`. Nếu API server bị chiếm quyền, kẻ tấn công cũng không xóa được bảng và không đọc được bảng của sổ cái nằm cùng database.

## 7. Bằng chứng

Mọi test chạy với loopdb thật (và loopdb-tls thật cho phần TLS). Đặt `LOOPKUBE_REQUIRE_DB=1` (CI luôn đặt) thì thiếu database là test hỏng, không phải bị bỏ qua.

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| hai PUT đồng thời cùng `resourceVersion` → đúng một `409` | `TestConcurrentPutsExactlyOne409` (HTTP, 30 vòng), `TestConcurrentUpdatesExactlyOneWins` (store, 50 vòng) | mỗi vòng đúng một 200 và một 409 |
| watch không mất, không lặp qua 10.000 lần ghi | `TestWatchSeesEveryChangeExactlyOnce` | 4 writer song song, 10.000 lần ghi trộn create, update và ghi vào namespace khác. Watcher nhận 9.048 event của `default`, khớp từng `(type, name, rv)`, version tăng ngặt. Mất 13,2 s trên laptop Windows |
| kill -9 API server → client hội tụ | `TestKill9ResumesWithoutLoss`, `TestGoneThenRelistConverges` | xem dưới |
| kill -9 loopdb → `503`, không trả dữ liệu cũ | `TestUnavailableIs503`, `TestUnavailableThenRecovers` | GET, list, watch, create đều `503`; body không chứa dữ liệu hay địa chỉ; loopdb lên lại thì cùng process chạy tiếp; lần create gửi lúc loopdb chết không tồn tại |
| tài khoản API chỉ có quyền trên bảng của nó | `TestLeastPrivilege` | 5 lệnh vượt quyền đều nhận `42501` |

**Một chỗ lệch so với kế hoạch, theo hướng tốt hơn.** Kế hoạch viết "kill -9 API server → client nhận `410` → list lại". Câu đó đúng với một API server giữ event trong bộ nhớ: chết là mất. Ở đây event nằm trong loopdb, cùng giao dịch với object. Vì vậy `TestKill9ResumesWithoutLoss` làm như sau:
1. watcher đọc 100 event;
2. 50 lần ghi nữa xảy ra, rồi API server bị kill -9;
3. trong lúc nó chết, *một API server khác* ghi thêm 50 lần;
4. API server khởi động lại, watcher đi tiếp từ version cũ và nhận đủ 200 pod, mỗi pod đúng một lần, không cần list lại.

`410` vẫn xảy ra khi đúng nghĩa của nó: event đã bị compact. `TestGoneThenRelistConverges` chạy server với `--retain 5`, cho watcher tụt lại, thấy `410`, list lại, watch tiếp qua vài lần tạo và xóa, rồi so trạng thái của watcher với một list mới: khớp.

Các phần khác:
- client pg: vector của RFC 7677, server yếu hay giả bị từ chối, trust bị từ chối, TLS qua loopdb-tls (hạ cấp bị từ chối, chứng chỉ lạ bị từ chối), server chết làm kết nối hỏng gọn gàng, 4 kết nối × 50 UPDATE ra đúng 200;
- watch đợi đúng thời hạn, được commit đánh thức ngay, thấy lần ghi của API server khác, `timeoutSeconds=3600` bị cắt theo `MaxWatch`;
- list theo namespace không lẫn `a` với `a-x` (khoảng key `pods/a/` tới `pods/a0`);
- CI chạy toàn bộ với `-race`.

**Mutation testing.** Một runner viết bằng Go áp từng mutant vào code, chạy toàn bộ test với loopdb thật, rồi trả code về. Mỗi mutant phá một bất biến:
- không tăng bộ đếm, bỏ kiểm `resourceVersion` hay `uid`;
- `/status` đổi spec, bind hai lần;
- không `410` sau compact, watch bỏ lọc namespace, watch nhảy qua batch đầy, không đánh thức khi commit, không poll API server khác;
- cấp quyền thiếu, lỗi kết nối không thành `503`, `503` lộ chi tiết;
- bỏ giới hạn body, bỏ kiểm chữ ký SCRAM, nhận trust, nhận dữ liệu sau `'S'`.

Kết quả: **48/48 bị bắt**, nhưng không phải ngay từ đầu. Lần chạy đầu bắt được 35:
- 6 mutant không biên dịch được, vì thay điều kiện bằng `if false` làm thừa biến. Runner tính những mutant này là *không hợp lệ*, không tính là bị bắt. Viết lại thành `điều kiện && false` thì chúng chạy được;
- 7 mutant sống sót thật, mỗi cái chỉ ra một lỗ hổng của test:

| Mutant sống sót | Lỗ hổng | Test thêm |
|---|---|---|
| khoảng key của list quá rộng | không có namespace nào xếp ngay sau `a/` | thêm namespace `ab` vào `TestListIsScoped` |
| watch bỏ lọc theo loại | event của loại khác đều xảy ra trước list | `TestWatchFiltersByKind` |
| watch nhảy qua batch đầy | watcher chưa bao giờ tụt quá 500 event | `TestWatchCatchesUpAcrossBatches`: 1200 event phải về đủ qua đúng 3 câu trả lời |
| không poll API server khác | test vẫn qua sau khi chờ hết hạn | đo thời gian: phải thấy trong 3 s dù hạn là 10 s |
| nhận JSON thừa phía sau | giá trị thứ hai trong test đã hỏng vì trường lạ | dùng `{}` làm giá trị thứ hai |
| nhận `resourceVersion` âm | chưa có ca nào | `resourceVersion=-1` → `400` |
| nhận dữ liệu sau `'S'` | chưa có server giả nào chèn dữ liệu | `TestDataInjectedAfterTheTLSAnswerIsRefused`: server giả trả `'S'` kèm một message `AuthenticationOk`, và trả `'N'` |

Chạy lại 13 mutant đó thì cả 13 bị bắt. Runner kiểm trước rằng mỗi mẫu thay thế xuất hiện đúng một lần trong code, nên không có mutant nào "bị bắt" vì không áp được. Go cache bản build theo nội dung file, nên không gặp lại chuyện binary cũ như với cargo ở [loopbox 05](../loopbox/05-images.md).

## 8. So với Kubernetes

| | Kubernetes | loopkube B1 |
|---|---|---|
| kho trạng thái | etcd (Raft, MVCC) | loopdb (một writer, serializable, WAL) |
| `resourceVersion` | revision của etcd | bộ đếm trong cùng giao dịch |
| watch | stream HTTP chunked, watch cache trong API server | long-poll đọc thẳng `kube_events` |
| sau khi API server restart | watch cache mất, client có thể nhận `410` | event nằm trong DB, watch đi tiếp |
| compaction | etcd compact theo revision | `--retain` event mới nhất, mốc ở `counter id 2` |
| optimistic concurrency | `resourceVersion` trong `PUT` | y hệt |
| status subresource, binding | có | có |
| xác thực và TLS | client cert, token, RBAC | B1 chưa có; [B2](02-node-agent.md) thêm bearer token và NodeRestriction; TLS và các vai trò còn lại ở B6 |

Đổi lại sự đơn giản: mỗi watch là một vòng truy vấn database, nên không mở rộng tới hàng nghìn watcher như watch cache của Kubernetes. Với vài chục thành phần của một cụm nhỏ thì đủ, và đổi lại ta có một nguồn sự thật duy nhất.

## 9. Giới hạn

- Ở B1 chưa có xác thực. [B2](02-node-agent.md) đã thêm bearer token (danh tính `admin` và `node:<tên>`) cùng NodeRestriction. TLS phía client và các vai trò scheduler, controller để tới B6. Tới lúc đó API server nên nghe trên `127.0.0.1`.
- Không có `PATCH`, không có label selector khi list, không có field selector. Controller lọc phía client.
- Không có finalizer, và xóa không lan theo `ownerReferences` (garbage collection). B4 sẽ xóa con một cách tường minh.
- Một lần ghi là năm round trip tới loopdb. Throughput bị giới hạn bởi writer duy nhất của loopdb, khoảng 750 lần ghi/giây trên máy phát triển. Thế là thừa cho control plane.
- Kết nối nằm trong pool mà database đã restart thì lần dùng đầu nhận `503`. Client retry là đủ. Server không tự retry vì không phân biệt được "chưa gửi" với "đã gửi `COMMIT`".
