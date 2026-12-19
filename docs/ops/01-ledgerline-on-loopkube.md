# ops 01: Ledgerline chạy trên loopkube: image từ `scratch`, manifest theo từng bước, secret không qua argv

[Mục lục tài liệu](../README.md) · [Kế hoạch giai đoạn 6](00-plan-loopbox-loopkube.md) · [loopbox 05 (image)](../loopbox/05-images.md) · [loopkube 05 (Service, Secret)](../loopkube/05-services-secrets.md) · [loopkube 06 (TLS, loopctl)](../loopkube/06-control-plane-security.md) · [loopdb 15 (loopdb-tls)](../loopdb/15-tls.md) · [ledger 04 (quyền tối thiểu)](../ledger/04-least-privilege.md)

Code:
- Image: [build-images.sh](../../deploy/loopkube/build-images.sh) và ba Boxfile trong [images/](../../deploy/loopkube/images/);
- manifest: [manifests/](../../deploy/loopkube/manifests/) (`10-data`, `20-migrate`, `30-fund`, `40-app`, `50-report`);
- toàn bộ quy trình, từ control plane tới báo cáo: [demo.sh](../../deploy/loopkube/demo.sh);
- loopdb-tls giám sát loopdb trong cùng container: [supervise.go](../../loopdb/tls-proxy/supervise.go), `--backend-wait` trong [main.go](../../loopdb/tls-proxy/main.go);
- ledger đọc mật khẩu từ file (`PGPASSWORD_FILE`): [Credentials.java](../../ledger/src/main/java/dev/ledgerline/Credentials.java); lệnh `publish` và `report --expect N`: [Main.java](../../ledger/src/main/java/dev/ledgerline/Main.java);
- job CI `ledgerline / on loopkube (root)` trong [ci.yml](../../.github/workflows/ci.yml).

Test:
- [supervise_test.go](../../loopdb/tls-proxy/supervise_test.go), [supervise_linux_test.go](../../loopdb/tls-proxy/supervise_linux_test.go): mã thoát của tiến trình con được trả lại, proxy chết thì con chết theo (`Pdeathsig`), con chết thì proxy thoát;
- [CredentialsTest.java](../../ledger/src/test/java/dev/ledgerline/CredentialsTest.java): file rỗng, file quá 4096 byte, đặt cả `PGPASSWORD` lẫn `PGPASSWORD_FILE` đều bị từ chối;
- `demo.sh` trong CI: chạy thật từ đầu tới cuối dưới root, rồi kiểm không còn gì sót lại (cgroup, tiến trình, thư mục, bridge, mount overlay).

Tới B6, loopbox và loopkube mới chỉ chạy các tiến trình test nhỏ. C1 đưa chính Ledgerline lên: loopdb, loopmq và các worker Java của `ledger/` chạy thành pod, nói chuyện với nhau qua Service, lấy mật khẩu và chứng chỉ từ Secret, dữ liệu nằm trên volume của StatefulSet.

## 1. Chạy thế nào

```bash
# Image (cần root vì loopbox build trong namespace riêng).
sudo env LOOPBOX=.../loopbox STORE=/var/lib/loopbox \
     LOOPDB_SERVER=.../loopdb-server LOOPDB_TLS=.../loopdb-tls LOOPMQ_BROKER=.../loopmq-broker \
     LEDGER_JARS=.../jars JAVA_HOME=/usr/lib/jvm/21 \
     deploy/loopkube/build-images.sh

# Toàn bộ: control plane, một node, năm bước manifest, báo cáo.
sudo env LOOPBOX=... LOOPDB_SERVER=... LOOPDB_PASSWD=... LOOPDB_TLS=... LOOPMQ_BROKER=... \
     LOOPKUBE_BIN=.../bin LEDGER_JARS=... JAVA_HOME=... \
     unshare -n sh -c 'ip link set lo up && exec deploy/loopkube/demo.sh'
```

`demo.sh` từ chối chạy trong network namespace của máy: bridge `loopbr0` và các veth của pod chỉ tồn tại trong namespace do `unshare -n` tạo, rồi biến mất cùng nó. Không có `LEDGER_JARS` thì script dừng sau bước 10 (chỉ loopdb và loopmq); cách này chạy được trong WSL, nơi không cài JDK.

## 2. Bố cục

Bố cục dưới đây là sau C2: bốn bước chạy một lần là `Job` (lúc C1 chúng là pod trần, và chaos ở [ops 02 §4](02-chaos-on-loopkube.md) cho thấy vì sao không được như vậy), publisher gửi 3000 execution với 100 execution/s. Bằng chứng ở §7 là lần chạy của C1, với 2000 execution gửi một mạch.

```
control plane (tiến trình thường trên máy)
  loopdb riêng 127.0.0.1:16432 ← loopkube-apiserver (TLS 1.3, 127.0.0.1:6443)
                                   ↑ scheduler, controller manager, loopctl (mỗi cái một token)
node-1: loopkube-agent --net bridge --cpus 4 --memory 6g, proxy Service trên 10.88.0.1

namespace ledgerline
  StatefulSet loopdb  (1)  loopdb-tls :5432 ──loopback──▶ loopdb-server 127.0.0.1:5433, /data
  StatefulSet loopmq  (1)  loopmq-broker :9092, /data
  Job ledger-migrate       migrate --grant-worker ledger_worker   (as ledger_owner)
  Job ledger-fund          fund --accounts 1-20                    (as ledger_owner)
  ReplicaSet ledger-worker (2)  settle --bus loopmq://loopmq:9092  (as ledger_worker)
  Job ledger-publish       publish --trades 3000 --rate 100 --seed 42  (không cần DB)
  Job ledger-report        report --accounts 1-20 --expect 3000
```

Các bước đi theo thứ tự, bước sau chỉ bắt đầu khi bước trước đạt trạng thái cần (`Ready` hoặc `Succeeded`). Kubernetes cũng không có thứ tự giữa các manifest: thứ tự là việc của người vận hành hoặc công cụ (Helm hook, Argo CD sync wave). Ở đây `demo.sh` đóng vai đó.

Mọi kết nối tới loopdb đều qua TLS với `sslmode=verify-full`: JDBC URL là `jdbc:postgresql://loopdb:5432/ledger?sslmode=verify-full&sslrootcert=/secrets/<x>/ca.crt`. Tên `loopdb` có trong `/etc/hosts` của pod (B5) và có trong SAN của chứng chỉ, nên pgjdbc kiểm được tên máy chủ.

## 3. Image từ `scratch`

Cả ba image đều là `FROM scratch` cộng với một `COPY rootfs /`. `build-images.sh` dựng thư mục `rootfs`:
- binary cần chạy;
- mọi thư viện dùng chung mà `ldd` báo cho binary đó, chép đúng đường dẫn (kể cả loader `ld-linux-x86-64.so.2`);
- `/tmp` mode 1777, các điểm mount `/data` và `/secrets`.

Không có shell, không có trình quản lý gói, không có `ls`. Container bị chiếm cũng không có công cụ nào để dùng tiếp.

| Image | Kích thước | Nội dung |
|---|---|---|
| `ledgerline-loopdb` | 19M | `loopdb-server` (Rust), `loopdb-tls` (Go, tĩnh) và các thư viện `ldd` báo cho loopdb-server |
| `ledgerline-loopmq` | 6,2M | `loopmq-broker` (C++) và các thư viện `ldd` báo (libstdc++, libc, …) |
| `ledgerline-ledger` | 117M | JRE cắt bằng jlink, các jar của `ledger/` |

**JRE của ledger.** `jdeps --print-module-deps` liệt kê các module mà code thực sự dùng. `jlink` dựng một JRE chỉ có các module đó, cộng thêm `jdk.crypto.ec`. Không công cụ phân tích tĩnh nào thấy `jdk.crypto.ec`: JSSE nạp nó qua `ServiceLoader` lúc bắt tay TLS với chứng chỉ ECDSA của loopdb-tls. Thiếu nó thì `migrate` hỏng ngay lần kết nối đầu tiên. Danh sách module lần chạy CI xanh: `java.base, java.desktop, java.management, java.naming, java.security.jgss, java.security.sasl, java.sql, jdk.unsupported, jdk.crypto.ec`.

Tùy chọn JVM nằm trong `ENV JAVA_TOOL_OPTIONS` của Boxfile:
- `-XX:+UseSerialGC`: pod 250 milliCPU, GC song song chỉ thêm luồng tranh nhau;
- `-XX:MaxRAMPercentage=50`: heap theo `memory.max` của cgroup (512Mi), không theo RAM của máy;
- `-Xshare:off`: không dùng CDS archive (jlink chỉ tạo nó khi có `--generate-cds-archive`, mà build này không dùng).

**Lỗi gặp trong CI.** `jdeps` in cảnh báo "split package" ra **stdout**, không phải stderr. Lý do: mỗi jar vừa là đối tượng phân tích vừa nằm trên `--class-path`. Lần chạy đầu, `jlink` nhận cả đoạn cảnh báo làm tên module và báo `java.base not found`. Bản sửa lấy dòng cuối, rồi kiểm nó đúng dạng danh sách module (`^[a-z][a-z0-9.]*(,[a-z][a-z0-9.]*)*$`) trước khi đưa cho `jlink`. Không đúng dạng thì dừng kèm thông báo, không để `jlink` đoán.

## 4. Sidecar trong một container

Kế hoạch ban đầu đặt loopdb và loopdb-tls thành hai container của cùng một pod, như sidecar trong Kubernetes. Nhưng pod của loopkube chỉ có một container. Có hai cách:

| Cách | Được | Mất |
|---|---|---|
| Thêm pod nhiều container vào loopkube (chung netns, nhiều cgroup con) | Giống Kubernetes | Thay đổi lớn ở agent, loopbox, probe, restart |
| **loopdb-tls giám sát loopdb trong cùng container** (đã chọn) | Hop chữ rõ nằm trên loopback của container; không đổi loopkube | Hai tiến trình chung một giới hạn cgroup; restart cả cặp |

```
loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert ... --key ... \
  -- loopdb-server --data /data/ledger.db --auth-file /secrets/loopdb/users.auth --listen 127.0.0.1:5433
```

Phần sau `--` là tiến trình con. loopdb-tls lo vòng đời của cặp:
- **con chết thì proxy thoát** với mã của con (`128 + signal` nếu con bị signal giết; con thoát 0 cũng tính là 1, vì database không có lý do gì để tự thoát). Agent thấy container chết và restart theo `restartPolicy`. Proxy sống một mình mà không có backend thì chỉ trả lỗi cho mọi kết nối, còn readiness probe TCP vẫn xanh: đó là trạng thái tệ nhất;
- **proxy chết thì con chết theo**: `Pdeathsig = SIGKILL` (Linux). Kernel gửi signal này khi **luồng** đã fork ra con kết thúc, không phải khi tiến trình kết thúc. Runtime của Go có thể kết thúc luồng bất kỳ lúc nào, nên proxy gọi `runtime.LockOSThread` trước khi fork và giữ luồng đó tới cuối;
- **SIGTERM được chuyển cho con**, chờ một khoảng ân hạn, rồi SIGKILL;
- **`--backend-wait`**: proxy chỉ mở cổng 5432 sau khi loopdb đã nhận kết nối ở 5433. Nhờ vậy readiness probe TCP trên 5432 nghĩa là "database sẵn sàng", không chỉ "proxy đã chạy".

Bằng chứng cách ly: `demo.sh` thử nối tới `podIP:5433` từ node và kết nối bị từ chối. Cổng chữ rõ chỉ có trên loopback bên trong container.

## 5. Secret: tạo trên tmpfs, không đi qua argv hay env

`demo.sh` tạo mọi bí mật trong một thư mục trên `/run` (tmpfs, `umask 077`):
- hai mật khẩu ngẫu nhiên (`ledger_owner`, `ledger_worker`), băm SCRAM vào `users.auth` bằng `loopdb-passwd`, mật khẩu đi qua stdin;
- CA riêng cho loopdb và chứng chỉ server cho `loopdb`, `loopdb.ledgerline` (ECDSA P-256, `serverAuth`);
- một đoạn Python nhỏ đọc các file đó và ghi ra manifest Secret; `loopctl apply -f` đọc file manifest.

Pod nhận secret qua volume: agent ghi lên tmpfs, file 0444, mount chỉ đọc vào `/secrets/<tên>` (B5). Ledger đọc mật khẩu bằng `PGPASSWORD_FILE=/secrets/worker/password`, không phải `PGPASSWORD`: giá trị không bao giờ nằm trong môi trường của JVM.

**Bằng chứng:** cuối bước 50, một đoạn Python đọc hai mật khẩu từ file (để chính dòng lệnh của nó không chứa chúng) rồi quét `/proc/*/cmdline` và `/proc/*/environ` của mọi tiến trình trên máy: 180 tiến trình, không chỗ nào có.

Kubernetes cho phép cả hai cách (`env.valueFrom.secretKeyRef` và volume). Ledgerline chỉ dùng volume, vì biến môi trường dễ lộ hơn: tiến trình con thừa kế chúng, công cụ chẩn đoán thường in chúng ra, và chúng hiện trong `/proc/<pid>/environ` với bất kỳ ai cùng uid.

## 6. Quyền tối thiểu xuyên suốt

| Ai | Quyền |
|---|---|
| `ledger-migrate`, `ledger-fund` | `ledger_owner`: tạo bảng, `GRANT` cho worker, nạp tiền |
| `ledger-worker` (2 bản) | `ledger_worker`: chỉ các quyền `migrate --grant-worker` cấp (xem [ledger 04](../ledger/04-least-privilege.md)) |
| `ledger-publish` | không có tài khoản DB; chỉ cần loopmq |
| `ledger-report` | `ledger_owner` (đọc mọi bảng để kiểm bất biến) |
| agent của node-1 | token `node:node-1`: chỉ đọc secret mà pod trên node này dùng |
| `demo.sh` | token `admin` |

Mỗi pod có giới hạn riêng: 250 milliCPU; memory loopdb 256Mi, loopmq 128Mi, Java 512Mi; pids 128/64/256. Agent báo sức chứa pids của node bằng `--pids` (mặc định 4096). Lần chạy đầu trong WSL, cờ này chưa có: node báo sức chứa pids bằng 0, nên scheduler để hai pod `Pending` với lý do `Unschedulable: 1 pids`. Đúng luật B3, nhưng agent phải báo đủ.

## 7. Bằng chứng (CI, 2026-12-19, run 50499405176, ubuntu-24.04)

```
== 10 data: loopdb behind loopdb-tls, loopmq
loopdb-0         ready after 2s (restarts 0)
loopmq-0         ready after 0s (restarts 0)
loopdb   10.88.0.2:5432
loopmq   10.88.0.3:9092
loopdb 10.88.0.2:5433 (plain text) not reachable from the node: ok

== 20 migrate, 30 fund (one-shot pods, as the owner)
ledger-migrate   Succeeded after 9s (restarts 0)
ledger-fund      Succeeded after 9s (restarts 0)

== 40 app: two workers settle what the publisher sends
ledger-publish   Succeeded after 3s (restarts 0)
ledger-worker   2/2

== 50 report: every execution settled once, invariants hold
report 1: journal: TRADE=150 ...  [expected 2000 executions settled, found 150]
report 2: journal: TRADE=1750 ... [expected 2000 executions settled, found 1750]
journal: TRADE=2000 REJECTED=0
invariants: OK

== the passwords are in no process's command line or environment
checked 180 processes: ok
```

Đọc kết quả:
- `report --expect 2000` thoát 1 nếu `TRADE + REJECTED` khác 2000, hoặc nếu bất biến sổ cái sai: tổng bút toán của mỗi tài sản phải bằng 0, số dư lưu sẵn phải khớp tổng bút toán, và không khách hàng nào có số dư âm. Hai lần đầu thiếu vì worker còn đang settle, lần ba đủ. Nếu một execution được settle hai lần thì số này vượt 2000 và lần nào cũng sai, không bao giờ "đủ";
- `seed 42` cho đúng 2000 execution giống nhau ở mọi lần chạy (`Executions.fromSeed`). ID execution bắt đầu từ `seed × 10⁹`, nên hai lần publish với seed khác nhau không đụng ID của nhau;
- hai worker settle song song; bút toán trùng bị chặn bởi khóa idempotency `ledger_journal.event_id PRIMARY KEY` ([ledger 01](../ledger/01-overview-and-flows.md)), nên dù hai worker nhận cùng một execution thì vẫn chỉ có một bút toán. Không pod nào cần restart (`RESTARTS 0`);
- sau khi script thoát, CI kiểm không còn cgroup `lk-*`, tiến trình `loopkube-*`/`loopdb-*`/`loopmq-broker`/`dev.ledgerline`, thư mục tạm, bridge `loopbr0` hay mount overlay nào.

## 8. Khác kế hoạch, và vì sao

| Kế hoạch | Thực tế | Lý do |
|---|---|---|
| StatefulSet gateway (exchange) | Không có. Pod `ledger-publish` sinh execution | Gateway Quarkus chỉ nói Kafka (outbox → Kafka). loopmq có giao thức riêng, không phải Kafka. Đưa gateway lên cần adapter loopmq cho exchange, hoặc chạy Redpanda trong pod. Đó là việc riêng, không phải việc của orchestrator |
| JRE từ một tar rootfs ghim SHA-256 | JRE dựng bằng jlink từ JDK của máy build | Không cần tải thêm gì. Đổi lại, image ledger phụ thuộc JDK trên máy build (xem §9) |
| Pod hai container (loopdb + sidecar) | Một container, loopdb-tls giám sát loopdb | §4 |

## 9. Giới hạn cố ý

- **Image chưa tái tạo được.** Thư viện chép theo `ldd` của máy build. Máy có glibc khác thì ra image khác, và digest đổi. Hướng nâng cấp: rootfs nền ghim SHA-256 (ví dụ distroless), hoặc build tĩnh toàn bộ (musl cho loopdb và loopmq).
- **Container chạy với uid 0, và đó là root của host.** loopbox chưa có user namespace ([loopbox 03](../loopbox/03-privileges-seccomp.md) §giới hạn). Capability đã bỏ hết, có `no_new_privs`, seccomp và rootfs chỉ đọc, nên khả năng thoát ra thấp. Nhưng nếu thoát được thì đó là root. loopbox có `--user`, còn pod spec của loopkube chưa có trường tương đương `runAsUser`. Hướng nâng cấp: thêm trường đó, chown `/data` theo uid của pod.
- **loopmq chưa có TLS.** Lưu lượng giữa worker và loopmq là chữ rõ trên bridge của node. Hướng nâng cấp: đặt loopdb-tls (đã là proxy TLS tổng quát) trước loopmq theo cùng kiểu.
- **Một node.** Service proxy của B5 chỉ chọn endpoint cùng node. Hai node cần route giữa các subnet pod.
- **Thứ tự các bước nằm trong script**, không trong manifest. loopkube có Job (từ C2) nhưng chưa có init container hay hook.
- **Không có gateway** (§8), nên chaos ở C2 sẽ gây sự cố trong lúc `ledger-publish` gửi và worker settle.

## 10. So với Kubernetes

| | Ledgerline trên loopkube | Kubernetes thường gặp |
|---|---|---|
| Image | `FROM scratch` + thư viện từ `ldd`; JRE jlink | distroless hoặc `eclipse-temurin` (có shell, có apt) |
| Sidecar TLS | Một container, proxy giám sát con | Pod hai container (hoặc native sidecar, `restartPolicy: Always` trong init container, từ 1.28) |
| Secret vào app | Chỉ volume, `PGPASSWORD_FILE` | Thường là `secretKeyRef` vào env |
| Thứ tự triển khai | Script chờ `Ready`/`Succeeded` | Helm hook, Argo CD sync wave, init container |
| Việc chạy một lần | `Job` (từ C2: `backoffLimit`, `Complete`/`Failed`) | `Job` (thêm `completions`, `parallelism`, `ttlSecondsAfterFinished`) |
| Kiểm cuối | `report --expect N` trong pod, thử lại tới 30 lần | Thường là smoke test ngoài cụm |

## 11. Bước tiếp theo

C2 đã làm: [ops 02](02-chaos-on-loopkube.md), chaos trên chính cụm này.
