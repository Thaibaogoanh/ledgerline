# ops 00: Kế hoạch giai đoạn 6 — tự viết container runtime (loopbox) và orchestrator (loopkube)

[Mục lục tài liệu](../README.md) · [ROADMAP](../../ROADMAP.md) · [DESIGN](../DESIGN.md)

loopdb thay PostgreSQL, loopmq thay Kafka. Giai đoạn 6 đi tiếp theo đúng tinh thần đó: **không dùng Docker và Kubernetes có sẵn**, mà tự viết lại hai thứ ấy từ syscall trở lên.

- **loopbox** thay Docker và runc: chạy một tiến trình trong container thật, gồm namespace, cgroup v2, `pivot_root`, overlayfs, capability, seccomp, image và mạng.
- **loopkube** thay Kubernetes: API server, scheduler, controller và node agent, với trạng thái cụm **lưu trong loopdb**.

Đích cuối giữ nguyên lời hứa của dự án: Ledgerline chạy trên loopkube và loopbox, ta kill pod, tiến trình hay cả node agent bất kỳ lúc nào, sổ cái vẫn khớp tới từng đơn vị.

## Nói thẳng về phạm vi

Kubernetes có vài triệu dòng; Docker cộng containerd cộng runc cũng cỡ đó. Ta không viết lại tất cả. Ta viết **phần lõi để hiểu và chứng minh được**, khoảng 15–25 nghìn dòng, và ghi rõ cái gì bỏ qua:

| Có làm | Không làm (ghi rõ trong tài liệu) |
|---|---|
| namespace mnt/pid/uts/ipc/net, `pivot_root`, init PID 1 | user namespace và rootless (chỉ làm nếu còn sức, ở cuối) |
| cgroup v2: memory, cpu, pids | cgroup v1, device controller, blkio |
| bỏ capability, `no_new_privs`, seccomp BPF tự viết | AppArmor, SELinux |
| image riêng: layer tar, địa chỉ theo SHA-256, overlayfs | tương thích registry OCI, pull từ Docker Hub |
| mạng: bridge + veth qua netlink tự viết, publish port | CNI, iptables/nftables, IPv6 |
| API server JSON, watch, optimistic concurrency | YAML, CRD, admission webhook, aggregated API |
| scheduler filter + score, ReplicaSet, StatefulSet, phát hiện node chết | HPA, Ingress, DaemonSet, Job (có thể thêm sau) |
| Service bằng proxy userspace, Secret gắn vào tmpfs | kube-proxy iptables/IPVS, DNS server đầy đủ |
| một control plane, trạng thái trong loopdb | nhiều control plane, đồng thuận Raft như etcd |

## Chọn ngôn ngữ

| Thành phần | Ngôn ngữ | Vì sao |
|---|---|---|
| **loopbox** | **Rust, không dependency** (như loopdb), gọi syscall qua `extern "C"` tới libc mà std vốn đã link | Tạo container phải `unshare`/`setns`/`fork` khi tiến trình **còn một luồng**. Go không làm được vậy vì runtime Go luôn chạy nhiều luồng, nên runc phải nhúng một đoạn C (`nsexec`) chạy trước Go. Rust không có runtime nên làm thẳng được (youki, runtime viết bằng Rust, cũng chọn như vậy). Tái dùng SHA-256 đã viết và kiểm bằng vector FIPS trong [`loopdb/src/crypto.rs`](../../loopdb/src/crypto.rs). |
| **loopkube** | **Go, chỉ thư viện chuẩn** (như loopdb-tls) | Phần này là mạng, HTTP, JSON và nhiều vòng điều khiển chạy song song: `net/http`, `encoding/json`, goroutine và `context` có sẵn trong stdlib. Kubernetes thật cũng viết bằng Go, nên dễ đối chiếu. Go ≥ 1.24 có `crypto/pbkdf2` để viết client SCRAM cho loopdb. |

**So với dùng một ngôn ngữ cho cả hai:**
- Viết loopkube bằng Rust thì phải tự viết HTTP server, JSON và thread pool, chậm mà không học thêm được gì.
- Viết loopbox bằng Go thì phải đi đường vòng qua C như runc.

## Kiến trúc

```
loopctl (CLI) ──HTTP/JSON──▶ loopkube-apiserver ──pgwire+SCRAM qua loopdb-tls──▶ loopdb
                               ▲      ▲      ▲
                       watch   │      │      │  watch
        loopkube-scheduler ────┘      │      └──── loopkube-controllers
                                      │                 (ReplicaSet, StatefulSet, node lifecycle, endpoints)
                       loopkube-agent (mỗi node một tiến trình)
                                      │ gọi binary, như kubelet gọi runc
                                      ▼
                                   loopbox ──▶ namespace + cgroup + overlayfs ──▶ tiến trình của pod
```

**Những quyết định chính:**

1. **API server là bên duy nhất đọc ghi loopdb.** Scheduler, controller và agent chỉ nói chuyện với API server, đúng như Kubernetes làm với etcd.
2. **Watch không cần LISTEN/NOTIFY.**
   - Mọi lần ghi đều đi qua API server, nên nó gán `resourceVersion` tăng dần (một dòng đếm trong loopdb, tăng trong cùng transaction với lần ghi) và phát sự kiện từ bộ nhớ.
   - Client watch bằng long-poll `?watch=1&resourceVersion=N`.
   - Khi API server khởi động lại, client nhận `410 Gone` rồi list lại từ đầu. Đây chính là cơ chế watch cache của Kubernetes.
3. **Ghi có điều kiện:** `UPDATE … WHERE resource_version = $cũ`. Nếu 0 dòng bị đổi thì trả về `409 Conflict`. Hai scheduler cùng bind một pod thì chỉ một bên thắng.
4. **loopbox không có daemon, giống runc và podman.** Agent gọi binary `loopbox`. Trạng thái container nằm trong một thư mục state. Agent chết thì container vẫn chạy, và agent lên lại đọc lại được trạng thái.
5. **Pod là một network namespace dùng chung.** loopbox tạo container "pause" giữ netns; các container khác `setns` vào đó. Nhờ vậy loopdb và loopdb-tls nói chuyện qua `127.0.0.1` như thiết kế ở [loopdb 15](../loopdb/15-tls.md).

## Các mốc

Mỗi mốc là một commit (hoặc vài commit), mỗi mốc có test tự động chạy trong CI, có bài viết tiếng Việt, và có mutation testing cho phần logic.

### Phần A — loopbox

**A1. Tiến trình bị cô lập.**
- `loopbox run --rootfs DIR -- CMD`: `unshare` mnt/pid/uts/ipc, mount private, bind rootfs rồi `pivot_root`, gỡ root cũ, mount `/proc` mới, `/dev` tối thiểu (null, zero, random, urandom, tty qua bind), đặt hostname.
- Init PID 1 tự viết: thu dọn zombie và chuyển tiếp SIGTERM/SIGINT; mã thoát của container là mã thoát của tiến trình chính.
- **Bằng chứng:**
  - trong container, `ps` chỉ thấy PID 1 và chính nó;
  - đổi hostname không ảnh hưởng host;
  - không đọc được file ngoài rootfs, kể cả qua `/proc/1/root` của host;
  - 100 tiến trình con mồ côi đều được thu dọn;
  - SIGTERM tới loopbox → tiến trình trong container nhận được và mã thoát đúng.

**A2. Giới hạn tài nguyên bằng cgroup v2.**
- Mỗi container một cgroup con, đặt `memory.max`, `memory.swap.max=0`, `cpu.max`, `pids.max`. Đọc `memory.events` để báo `OOMKilled`.
- **Bằng chứng:**
  - cấp phát vượt `memory.max` → bị kill, trạng thái `OOMKilled`;
  - fork bomb dừng ở `pids.max`, host không sao;
  - `cpu.max=50000 100000` → đo được khoảng 50% một nhân (sai số ghi rõ);
  - xóa container thì cgroup cũng biến mất.

**A3. Siết quyền.**
- Bỏ capability (bounding set qua `prctl`, rồi `capset`), `PR_SET_NO_NEW_PRIVS`, đổi sang uid/gid không phải root, rootfs chỉ đọc kèm `/tmp` tmpfs.
- Seccomp: tự dựng chương trình BPF chặn `mount`, `umount2`, `ptrace`, `kexec_load`, `init_module`, `bpf`, `unshare`, `setns`, `keyctl`… và kiểm tra `arch` trước để chặn né bằng syscall x32/i386.
- **Bằng chứng (test âm):**
  - `mount` trong container trả `EPERM`;
  - `chown` file của root thất bại;
  - ghi vào `/` thất bại, ghi `/tmp` được;
  - binary setuid không nâng được quyền;
  - syscall gọi qua ABI 32 bit bị chặn.

**A4. Image của riêng mình.**
- `loopbox build -f Boxfile`, cú pháp nhỏ: `FROM scratch|<digest>`, `COPY`, `ENV`, `USER`, `WORKDIR`, `ENTRYPOINT`.
- Mỗi lớp là một file tar (định dạng ustar, tự đọc ghi) có địa chỉ là SHA-256 của nó, cùng một manifest JSON nhỏ.
- Khi chạy: ghép các lớp bằng overlayfs (`lowerdir` là các lớp, `upperdir` riêng cho mỗi container).
- Build tái lập được: mtime, uid và thứ tự file chuẩn hóa → **cùng nguồn thì cùng digest**.
- **Bằng chứng:**
  - build hai lần ra cùng digest;
  - sửa một byte trong một lớp → `loopbox` từ chối chạy vì digest sai;
  - tar có đường dẫn `../` hoặc symlink trỏ ra ngoài → bị từ chối (lỗi kinh điển của các trình giải nén);
  - image loopdb dựng từ `scratch` cộng binary Rust build tĩnh chạy được.

**A5. Mạng.**
- Netns riêng cho mỗi pod. Tự viết client **rtnetlink** để tạo bridge `loopbr0`, cặp veth, gán IP, bật link và thêm route mặc định.
- IPAM đơn giản bằng một file có khóa. Publish port bằng proxy TCP userspace trên host, chưa dùng iptables.
- **Bằng chứng:**
  - hai container trên cùng bridge kết nối TCP được với nhau;
  - port publish truy cập được từ host;
  - xóa container thì veth và IP được trả lại, chạy 1000 lần không rò.

**A6. Vòng đời.**
- `create`, `start`, `kill`, `wait`, `delete`, `ps`, `logs`; state dir có khóa file. Log stdout/stderr ghi ra file, có giới hạn kích thước.
- **Xóa an toàn:**
  - chỉ xóa bên trong state root;
  - không đi theo symlink;
  - **kiểm tra không còn mount nào bên dưới trước khi xóa**. Xóa một rootfs còn bind-mount thư mục host thì sẽ xóa luôn dữ liệu host; đây là lỗi thật đã xảy ra với nhiều runtime.
- **Bằng chứng:**
  - kill -9 chính loopbox giữa chừng → lần sau `ps` báo đúng trạng thái;
  - test cố tình để lại bind mount → `delete` từ chối, dữ liệu host còn nguyên.

**A7 (tùy chọn). Kiểm thử đối chiếu với runc.**
- Đọc một tập con `config.json` của OCI runtime spec.
- Cùng một bundle chạy bằng runc và bằng loopbox, rồi so `/proc/self/status` (CapEff, NoNewPrivs, Seccomp), cgroup và mount.

### Phần B — loopkube

**B1. API server và kho trạng thái.**
- Các đối tượng: Node, Pod, ReplicaSet, StatefulSet, Service, Endpoints, Secret. Mỗi đối tượng có `metadata.name`, `namespace`, `uid`, `resourceVersion`, `generation`, rồi `spec` và `status` tách nhau.
- REST: `GET/POST/PUT/DELETE`, subresource `/status` và `/binding`, watch bằng long-poll.
- Client pgwire tối giản bằng Go gồm startup, SCRAM-SHA-256, extended query và TLS qua loopdb-tls. API server dùng tài khoản loopdb **chỉ có quyền trên các bảng của nó** (dùng lại [loopdb 13](../loopdb/13-privileges.md)).
- **Bằng chứng:**
  - hai PUT đồng thời với cùng `resourceVersion` → đúng một bên `409`;
  - watch không mất và không lặp sự kiện qua 10.000 lần ghi;
  - kill -9 API server → client nhận `410` → list lại và hội tụ;
  - kill -9 loopdb → API server trả `503`, không trả dữ liệu cũ.

**B2. Node agent.**
- Đăng ký Node và gia hạn lease mỗi vài giây.
- Vòng đồng bộ: pod được gán cho node này → gọi loopbox để tạo, chạy hoặc xóa.
- Probe liveness và readiness (TCP và exec). Khởi động lại với backoff 10s, 20s… tối đa 5 phút (CrashLoopBackOff). Báo `status` lên API server.
- Agent chỉ được đọc ghi pod của **chính node mình**, giống NodeRestriction.
- **Bằng chứng:**
  - container chết → được khởi động lại với backoff đo được;
  - kill -9 agent → container vẫn chạy → agent lên lại nhận lại container, không tạo trùng;
  - agent node A cố sửa pod của node B → `403`.

**B3. Scheduler.**
- Lọc (đủ CPU/memory theo requests, `nodeSelector`, node Ready), chấm điểm (ít tải nhất), rồi bind qua subresource có điều kiện.
- **Bằng chứng:**
  - 100 pod lên 3 node không node nào vượt sức chứa;
  - pod không node nào chứa nổi → ở lại `Pending` kèm lý do;
  - chạy hai scheduler song song → không pod nào bị bind hai lần.

**B4. Controller.**
- **ReplicaSet:** so số pod hiện có với `replicas`, tạo hoặc xóa cho khớp; pod có `ownerReference`.
- **StatefulSet:** tên cố định `loopdb-0`, tạo theo thứ tự, volume cục bộ gắn với node.
- **Node lifecycle:** lease hết hạn → node `NotReady` → sau một thời gian chờ, pod **không có trạng thái** bị dời đi.
  - Pod StatefulSet **không** bị dời vì volume nằm trên node đó: tạo bản thứ hai trong khi bản cũ có thể vẫn đang ghi là cách mất dữ liệu (split brain).
  - Ghi rõ đây là lựa chọn an toàn hơn sẵn sàng, Kubernetes cũng xử lý như vậy.
- **Bằng chứng:**
  - xóa pod → controller tạo lại đúng số lượng;
  - dừng agent của một node → pod stateless sang node khác, `loopdb-0` chờ;
  - không bao giờ có hai `loopdb-0` cùng chạy (kiểm tra bằng file khóa trong volume).

**B5. Service và Secret.**
- Controller endpoints theo dõi pod Ready.
- Trên mỗi node, một proxy userspace nghe trên cổng của Service, chia đều tới endpoints và cập nhật theo watch.
- Tên service đưa vào container qua `/etc/hosts`.
- Secret được agent ghi vào tmpfs, gắn chỉ đọc vào container. **Không bao giờ** truyền qua tham số dòng lệnh hay ghi vào log.
- **Bằng chứng:**
  - pod hết Ready → proxy ngừng gửi tới pod đó trong vòng một chu kỳ probe;
  - tìm giá trị secret trong mọi file log và trong `/proc/*/cmdline` → không thấy.

**B6. Bảo mật control plane.**
- API server chạy TLS bằng CA tự sinh cho mỗi cụm. Mỗi thành phần có token riêng.
- Phân quyền đơn giản: admin, scheduler, controller, `node:<tên>`.
- `loopctl` đọc manifest JSON.
- **Bằng chứng:** gọi không có token → `401`; token của node gọi API của scheduler → `403`.

### Phần C — Ledgerline chạy trên loopkube

**C1. Đóng gói.**
- Boxfile cho loopdb, loopdb-tls, loopmq-broker, ledger worker (JRE lấy từ một tar rootfs ghim SHA-256) và gateway.
- Manifest JSON:
  - StatefulSet `loopdb` (pod gồm loopdb và sidecar loopdb-tls);
  - StatefulSet `loopmq`;
  - pod chạy một lần cho `ledger migrate --grant-worker`;
  - ReplicaSet worker;
  - StatefulSet gateway (outbox cần bền).

**C2. Chaos.**

| Sự cố | Cách gây ra |
|---|---|
| Pod bị xóa cứng | `loopctl delete pod` |
| Tiến trình chết, pod còn | `kill -9` bên trong container |
| OOM | hạ `memory.max` lúc đang chạy |
| Node agent chết | `kill -9` agent |
| Node mất hẳn | kill agent, kill mọi container, xóa netns |
| Control plane chết | `kill -9` API server hoặc loopdb của control plane |

- Tất cả chạy trong lúc gateway nhận lệnh và worker đang settle.
- **Bằng chứng:**
  - mọi execution đều có đúng một bút toán;
  - bất biến sổ cái đúng;
  - seed lặp lại được;
  - đếm số lần kill từng loại;
  - so với chaos tiến trình ở [ledger 03](../ledger/03-chaos-testing.md).

## Môi trường phát triển và test

loopbox dùng syscall chỉ Linux có, và cần root (hoặc `CAP_SYS_ADMIN`). Máy hiện tại là Windows, WSL chỉ có distro `docker-desktop`.

| Nơi | Dùng cho | Ghi chú |
|---|---|---|
| **GitHub Actions `ubuntu-24.04`** | CI cho mọi mốc | Máy ảo dùng một lần, có `sudo`, cgroup v2, overlayfs. Test cần root chạy bằng `sudo -E`. |
| **WSL Ubuntu 24.04 riêng, đặt trên ổ E** | Phát triển hằng ngày | Cần cài thêm (khoảng 1–2 GB), cần người dùng đồng ý. Không có thì mỗi lần sửa phải chờ CI, chậm hơn nhiều. |
| Container privileged trong Docker Desktop | Phương án dự phòng | Chạy được, nhưng cgroup lồng trong cgroup của Docker làm kết quả A2 khó đọc. |

**Quy tắc an toàn khi test:**
- test cần root **chỉ** chạy trong máy ảo CI hoặc distro WSL dành riêng, không bao giờ trên server thật;
- mọi đường dẫn bị xóa phải nằm trong state root của test;
- test dọn netns, veth và cgroup của chính nó, rồi kiểm tra không còn sót.

## Tài liệu sẽ viết (tiếng Việt, mỗi mốc một bài)

| Phần | Bài viết |
|---|---|
| **loopbox** | 1. Namespace và `pivot_root`: vì sao không dùng `chroot`. 2. PID 1 và zombie. 3. cgroup v2 và OOM. 4. Capability, `no_new_privs`, seccomp BPF. 5. Image: tar, digest, overlayfs, build tái lập. 6. netlink, veth và bridge. 7. Xóa an toàn và các lỗi runtime thật đã gặp. |
| **loopkube** | 1. Mô hình khai báo và vòng điều khiển. 2. resourceVersion, watch và 409. 3. Node agent và lease. 4. Scheduler. 5. StatefulSet và vì sao không dời pod có trạng thái. 6. Service và Secret. 7. Phân quyền control plane. |
| **Đối chiếu** | Mỗi bài có một bảng "loopbox/loopkube làm thế này, runc/Kubernetes làm thế kia, khác ở đâu và vì sao". |

## Thứ tự làm

A1 → A2 → A3 → A6 (cần sớm để test dọn được) → A4 → A5 → B1 → B2 → B3 → B4 → B5 → B6 → C1 → C2. A7 làm khi có thời gian.

Phần A dùng được ngay cả khi không có phần B: `loopbox run` đã là một container runtime chạy được loopdb từ image `scratch`.
