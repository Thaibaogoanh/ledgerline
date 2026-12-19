# loopkube 02: Node agent — đăng ký node, chạy pod bằng loopbox, NodeRestriction

[Mục lục tài liệu](../README.md) · [loopkube 01](01-api-server.md) · [loopkube 03: scheduler](03-scheduler.md) · [loopbox 04: vòng đời](../loopbox/04-lifecycle.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- agent: [agent.go](../../loopkube/internal/agent/agent.go), [probe.go](../../loopkube/internal/agent/probe.go), [runtime.go](../../loopkube/internal/agent/runtime.go), [cmd/loopkube-agent](../../loopkube/cmd/loopkube-agent/main.go);
- token và phân quyền: [auth.go](../../loopkube/internal/apiserver/auth.go);
- client dùng chung: [client.go](../../loopkube/internal/client/client.go);
- kiểu Pod và Node: [pod.go](../../loopkube/internal/api/pod.go).

Test: [agent_test.go](../../loopkube/internal/agent/agent_test.go) (runtime giả, chạy mọi nơi), [runtime_test.go](../../loopkube/internal/agent/runtime_test.go), [cmd/loopkube-agent/main_test.go](../../loopkube/cmd/loopkube-agent/main_test.go) (loopbox thật, cần root).

Ở Kubernetes, kubelet là tiến trình chạy trên mỗi node. Nó đăng ký node với API server, gia hạn lease để báo node còn sống, rồi liên tục so "pod nào được gán cho node này" với "container nào đang chạy" và sửa cho khớp. loopkube-agent làm đúng việc đó, và giao việc chạy container cho [loopbox](../loopbox/04-lifecycle.md).

## 1. Dùng thế nào

```bash
# Trên API server: file token chỉ chứa SHA-256 của token, không chứa token.
# Từ B6, `loopkube-apiserver init` tạo file này cùng CA và chứng chỉ (loopkube 06).
printf '%s' "$NODE1_TOKEN" | sha256sum | awk '{print $1" node:node-1"}' >> tokens
loopkube-apiserver serve --tokens-file tokens --tls-cert apiserver.pem --tls-key apiserver-key.pem \
    --db ... --db-user kube --db-password-file pw

# Trên node (root, vì loopbox cần root):
loopkube-agent --api https://10.0.0.1:6443 --ca /etc/loopkube/ca.pem \
    --token-file /etc/loopkube/token-node-node-1 \
    --node node-1 --loopbox /usr/local/bin/loopbox --cpus 4 --memory 8g
```

Một pod:

```json
{"metadata": {"name": "web"},
 "spec": {"nodeName": "node-1", "image": "busybox", "command": ["httpd", "-f", "-p", "8080"],
          "resources": {"milliCPU": 500, "memoryBytes": 67108864, "pids": 64},
          "restartPolicy": "Always",
          "readinessProbe": {"tcpPort": 8080, "periodSeconds": 2},
          "livenessProbe": {"tcpPort": 8080, "periodSeconds": 5, "failureThreshold": 3}}}
```

`resources` vừa là số scheduler (B3) dùng để xếp pod, vừa là giới hạn cgroup mà loopbox áp đặt. loopkube cho hai con số này bằng nhau, giống pod "Guaranteed" của Kubernetes. Test với loopbox thật xác nhận pod trên trở thành `memory.max = 67108864`, `cpu.max = 50000 100000`, `pids.max = 64` trong cgroup của container.

## 2. Token và phân quyền

B1 chưa có xác thực. B2 cần nó, vì bằng chứng của kế hoạch là "agent node A sửa pod của node B → `403`". Phần nhỏ nhất đủ dùng của B6 được làm luôn ở đây:

- **Bearer token.** File `--tokens-file` có dạng `<sha256 hex của token> <danh tính>`. Server chỉ giữ hash. Người đọc được file (hoặc bản sao lưu của nó) vẫn không có token nào. Lỗi khi đọc file không bao giờ in lại dòng bị lỗi: nếu ai đó lỡ dán token thật vào đó, nó không lọt vào log.
- **Danh tính:** `admin`, hoặc `node:<tên>`. B6 sẽ thêm scheduler và controller.
- **Không có token hoặc token sai → `401`.** `serve` từ chối khởi động nếu thiếu `--tokens-file`, trừ khi được gọi với `--insecure-no-auth` (chỉ dành cho test), và in cảnh báo khi chạy như vậy.

Quyền của `node:X` theo đúng plugin NodeRestriction của Kubernetes:

| | được | không được (`403`) |
|---|---|---|
| Node | đọc mọi node; tạo, sửa và ghi status của **node X** | node khác, xóa node |
| Pod | đọc, list, watch | tạo, sửa spec, xóa, bind; ghi status của pod **không gán cho X** |
| loại khác | — | mọi thao tác (Secret là việc của B5) |

Chỗ dễ sai: "pod này có gán cho X không" phải được kiểm trên **pod đã lưu**, không phải trên body của request. Nếu kiểm trên body, node A chỉ cần gửi `"nodeName": "node-a"` trong body là ghi được status của pod của B. Test làm đúng trò đó và nhận `403`. Việc kiểm cũng phải nằm **bên trong giao dịch ghi**: store nhận một `Guard` và chạy nó trên object vừa đọc trong cùng giao dịch, nên không có khe hở nào giữa lúc kiểm và lúc ghi (TOCTOU).

Guard chạy **trước** khi so `resourceVersion`. Lần đầu tôi đặt ngược lại, và test bắt được: node B nhận `409` thay vì `403`, tức là biết được version của một pod nó không có quyền ghi. Người không có quyền thì không được biết gì thêm.

## 3. Vòng đồng bộ

```
register: POST Node (409 = đã có, tức agent vừa khởi động lại), ghi status
heartbeat: mỗi 2 s ghi status.heartbeatTime  (lease; B4 dùng để biết node chết)
lặp:
  informer: list pod một lần, rồi watch; 410 thì list lại
  reconcile:
    container lk-<uid> mà pod không còn, hoặc đã gán sang node khác → xóa
    với mỗi pod gán cho node này:
      không có container, hết backoff      → loopbox create + start
      đang chạy                            → probe; liveness hỏng đủ số lần → giết
      đã dừng                              → ghi mã thoát; theo restartPolicy: chờ backoff rồi chạy lại, hoặc xong hẳn
      ghi status nếu khác lần trước
```

**Tên container lấy từ uid của pod, không phải tên pod:** `lk-<uid>`. Một pod bị xóa rồi tạo lại cùng tên là một pod *khác*, có uid khác, nên không thừa hưởng container cũ. Agent chạy với root, nên nó chỉ đụng tới container mang đúng dạng `lk-` + uid (kiểm bằng `ownID`, có unit test). Mọi tham số tới loopbox đi qua argv, không qua shell.

**Agent không giữ trạng thái nào quan trọng.** Thứ cần chạy đến từ API server. Thứ đang chạy lấy từ loopbox theo tên container. Vài con số phải sống qua một lần agent chết (số lần restart, lúc nào được restart tiếp, lúc container bắt đầu chạy) nằm trong status của pod. Agent mới đọc chúng lên khi gặp pod lần đầu. Nhờ vậy:
- kill -9 agent thì container vẫn chạy: mỗi container có monitor riêng của loopbox, không phụ thuộc agent;
- agent mới thấy `lk-<uid>` đang chạy thì nhận lại, không tạo container thứ hai;
- một backoff đang chờ không bị agent mới bỏ qua.

## 4. Restart có backoff

Container thoát thì quyết định theo `restartPolicy`:
- `Never`: pod thành `Succeeded` (mã 0) hoặc `Failed`;
- `OnFailure`: mã 0 là xong, khác 0 thì chạy lại;
- `Always` (mặc định): luôn chạy lại.

Mỗi lần chạy lại, thời gian chờ gấp đôi: 10 s, 20 s, 40 s… tối đa 5 phút, giống kubelet. Trong lúc chờ, status ghi `CrashLoopBackOff`, mã thoát lần trước và `nextRestartAt`. Một lần chạy kéo dài quá 10 phút được coi là không phải crash loop, nên bộ đếm về lại từ đầu. Container chết vì OOM được ghi `OOMKilled`, lấy từ `oom_killed` của loopbox. Lỗi khi start (ví dụ chưa có image) cũng vào backoff, thay vì thử lại liên tục.

## 5. Probe

- **TCP**: kết nối tới `podIP:port`;
- **exec**: chạy lệnh trong container qua `Runtime.Exec`.

Readiness quyết định `status.ready`. B5 chỉ gửi traffic tới pod Ready. Liveness hỏng `failureThreshold` lần liên tiếp thì agent giết container, và từ đó đi đúng đường của một lần thoát (tính restart, có backoff). `initialDelaySeconds` cho ứng dụng thời gian khởi động trước lần probe đầu tiên.

Trên loopbox thật, exec probe gọi `loopbox exec <container> -- <lệnh>` ([loopbox 07](../loopbox/07-exec.md)). Lệnh chạy trong namespace và cgroup của container, chịu đúng uid, capability và seccomp của COMMAND. Hết `timeoutSeconds` thì agent giết `loopbox exec`, và lệnh bên trong chết theo nhờ `PDEATHSIG`. Mã thoát 0 là đạt, khác 0 là hỏng.

## 6. Bằng chứng

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| container chết → khởi động lại với backoff đo được | `TestRestartBackoffDoublesUpToTheCap` | base 200 ms, trần 1600 ms. Khoảng cách đo được giữa các lần start: 217, 423, 826, 1629, 1632 ms. Không lần nào sớm hơn lịch, trễ nhiều nhất vài lần reconcile |
| kill -9 agent → container vẫn chạy → agent lên lại nhận container, không tạo trùng | `TestAgentOnLoopbox` (loopbox thật, root), `TestANewAgentAdoptsRunningContainers` | `init_pid` của container giữ nguyên sau kill -9 và sau khi agent mới lên; `restartCount` vẫn 0; `startedAt` không đổi; tổng số container không tăng |
| agent node A sửa pod của node B → `403` | `TestNodeRestriction` | 12 thao tác vượt quyền đều `403`, kể cả khi nói dối `nodeName` trong body; 4 token sai (không có, lạ, sai một ký tự, sai hoa thường) đều `401`; `/healthz` không cần token |

Thêm vào đó:
- `TestALongRunResetsTheBackoff`: các lần chạy dài không làm backoff tăng;
- `TestBackoffSurvivesAnAgentRestart`: agent mới không chạy lại trước `nextRestartAt`;
- `TestRestartPolicies`: đủ ba chính sách, cộng OOM;
- `TestStartErrorsBackOffToo`;
- `TestProbes`: Ready khi port mở; port đóng thì hết Ready, bị giết và chạy lại; exec probe đúng và sai;
- `TestAgentOnLoopbox` có thêm ba pod dùng exec probe trên loopbox thật: readiness đạt → Ready, readiness hỏng → không Ready, liveness hỏng → bị giết và chạy lại;
- `TestRunsOnlyPodsBoundToItsNode`: không đụng pod của node khác hay pod chưa gán; xóa pod thì container mất;
- `TestRegistersAndRenewsItsLease`;
- `TestPodSpecIsValidated`, `TestUpdateIfGuard`, `TestTokensFile`, `TestServeRequiresTokens` (file chứa token rõ bị từ chối mà không in token ra).

`TestAgentOnLoopbox` chạy agent dưới dạng tiến trình con, nên kill -9 đúng nghĩa. Pod dùng `--net none` để mạng của máy không bị đụng tới. Trên máy phát triển, test chạy trong WSL distro dành riêng: binary Linux được cross-compile từ Windows nên không phải cài Go vào distro. Trên CI có job riêng `loopkube / node agent on loopbox (root)` chạy trên VM dùng một lần, và sau khi chạy xong kiểm không còn cgroup, tiến trình, thư mục trạng thái hay mount overlay nào.

**Mutation testing.** Runner của B1 có thêm 38 mutant cho B2:
- phân quyền: node ghi status pod bất kỳ, guard không được truyền xuống hay không chạy, kiểm version trước quyền, không `401`, thiếu token thì thành admin, file chứa token rõ, `serve` chạy không cần token;
- kiểm spec của pod;
- agent: tên container lạ được chấp nhận, backoff không gấp đôi, không có trần, không reset, quên backoff hay restartCount khi agent khởi động lại, chạy pod của node khác, giữ container mồ côi, chính sách restart sai, bỏ qua liveness, readiness, ngưỡng hay thời gian trễ ban đầu, không báo OOM, không heartbeat, không truyền giới hạn CPU hay memory xuống loopbox.

Lần chạy đầu bắt được 22. 5 mutant không biên dịch được (lại vì biến thừa) và được viết lại. 11 mutant sống sót, và mỗi cái dẫn tới một sửa đổi:

| Mutant sống sót | Lý do | Sửa |
|---|---|---|
| danh tính lạ được mọi quyền | file token không bao giờ chứa danh tính lạ, nên HTTP không chạm tới được | unit test gọi thẳng `authorize` |
| quên restartCount khi agent khởi động lại | test nhận lại container chỉ dùng pod chưa restart lần nào | lần crash thứ hai sau khi agent khởi động lại phải là restart 2 |
| quên thời điểm start khi nhận lại | runtime giả báo thời điểm start với độ phân giải của đồng hồ Windows, nên hai giá trị trùng nhau | runtime giả báo theo giây, như loopbox |
| bỏ qua ngưỡng liveness | port đóng thì hỏng mãi, nên ngưỡng 1 hay 2 cũng như nhau | probe hỏng xen kẽ: không bao giờ hỏng đủ 2 lần liên tiếp, nên không được restart |
| bỏ qua thời gian trễ ban đầu | chưa có test nào | chưa Ready trong 1,5 s đầu |
| không truyền `--cpus`, `--memory` | chỉ test với loopbox thật nhìn thấy cgroup | chạy trong WSL: cả hai bị bắt (`cpu.max` thành `max 100000`, `memory.max` thành `max`) |
| informer nhận event cũ hơn bản đã ghi | **tương đương** | xem dưới |

Mutant cuối cùng có lúc *bị bắt*, và chính điều đó lộ ra một test chập chờn. Tôi chạy suite gốc ba lần, và một lần `TestALongRunResetsTheBackoff` hỏng. Nguyên nhân là chỗ sửa ở hàng thứ ba: runtime giả đo "thoát sau 400 ms" từ thời điểm start đã làm tròn tới giây, nên có lúc container thoát ngay và backoff tăng. Sau khi sửa (runtime giả giữ giờ chính xác để đo, chỉ *báo ra* theo giây), agent test xanh 5/5 lần và mutant đó sống sót đều đặn. Nó tương đương vì trong cùng một batch watch, event mới hơn luôn đến sau và ghi đè. Một bản cũ chen vào chỉ khiến agent thêm một lần ghi status, lần ghi đó nhận `409`, và vòng sau sửa lại.

Kết quả: **37/38 bị bắt, 1 tương đương**. Cộng với 48 mutant của B1 (chạy lại sau các thay đổi của B2), runner có 86 mutant.

## 7. So với kubelet

| | kubelet | loopkube-agent |
|---|---|---|
| runtime | CRI (containerd, CRI-O) qua gRPC | CLI loopbox, mỗi lần một tiến trình |
| định danh container | sandbox id + tên container, nhãn có uid của pod | `lk-<uid của pod>` |
| lease | object `Lease` trong `kube-node-lease` | `status.heartbeatTime` của Node |
| backoff | 10 s ×2 tới 5 phút, reset sau 10 phút | y hệt, chỉnh được bằng cờ |
| sau khi kubelet restart | hỏi CRI, nhận lại container | hỏi loopbox, nhận lại container; backoff và restartCount đọc lại từ status |
| NodeRestriction | admission plugin + Node authorizer | `authorize` + guard trong giao dịch |
| pod nhiều container, init container | có | chưa: một container mỗi pod |
| dừng êm (SIGTERM, grace period) | có | chưa: xóa là `delete --force` |

## 8. Giới hạn

- **Một container mỗi pod.** C1 cần loopdb cùng sidecar loopdb-tls chung một network namespace. Hướng làm: `loopbox --net container:<id>` để container thứ hai vào namespace của container đầu, và `spec.containers` thành danh sách.
- **Chưa dừng êm.** Xóa pod là giết bằng KILL. loopdb chịu được, vì WAL của nó an toàn khi crash, nhưng một pod nên nhận SIGTERM và có thời gian dọn dẹp. Phần này sẽ làm cùng B4, khi controller bắt đầu xóa pod.
- **Exec probe trên loopbox thật chờ B2b.**
- **Token đi qua HTTP thường** cho tới khi B6 bật TLS. Hiện tại chỉ chạy trên loopback hoặc mạng tin cậy.
- **Node được đọc mọi pod.** Kubernetes cũng vậy với list và watch. Secret thì khác: B5 chỉ cho node đọc Secret của pod gán cho nó.
- Probe chạy tuần tự trong vòng reconcile. Một TCP probe treo tốn tối đa `timeoutSeconds`, và giữ chậm các pod khác trong lúc đó. Với vài chục pod mỗi node thì chấp nhận được.
