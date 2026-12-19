# loopkube 03: Scheduler — chọn node, và vì sao API server không tin scheduler

[Mục lục tài liệu](../README.md) · [loopkube 01](01-api-server.md) · [loopkube 02](02-node-agent.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- scheduler: [scheduler.go](../../loopkube/internal/scheduler/scheduler.go), [cmd/loopkube-scheduler](../../loopkube/cmd/loopkube-scheduler/main.go);
- luật "pod có vừa node không", dùng chung cho scheduler và API server: [fit.go](../../loopkube/internal/api/fit.go);
- bind có điều kiện: `Bind` và `fits` trong [store.go](../../loopkube/internal/store/store.go);
- danh tính `scheduler`: [auth.go](../../loopkube/internal/apiserver/auth.go).

Test:
- [scheduler_test.go](../../loopkube/internal/scheduler/scheduler_test.go);
- `TestBindChecksTheNode` và `TestRacingBindsNeverOvercommit` trong [store_test.go](../../loopkube/internal/store/store_test.go);
- `TestSchedulerRights` trong [auth_test.go](../../loopkube/internal/apiserver/auth_test.go);
- [cmd/loopkube-scheduler/main_test.go](../../loopkube/cmd/loopkube-scheduler/main_test.go): binary thật, kill -9;
- bước scheduler trong `TestAgentOnLoopbox` ([cmd/loopkube-agent/main_test.go](../../loopkube/cmd/loopkube-agent/main_test.go)).

Đến B2, pod phải ghi sẵn `spec.nodeName` thì mới chạy. Scheduler là thành phần điền trường đó: nó nhìn các pod chưa có node, chọn cho mỗi pod một node, rồi gọi `/binding`.

## 1. Dùng thế nào

```bash
# Token của scheduler, trong file token của API server (chỉ chứa SHA-256):
printf '%s' "$SCHED_TOKEN" | sha256sum | awk '{print $1" scheduler"}' >> tokens

loopkube-scheduler --api http://10.0.0.1:6443 --token-file /etc/loopkube/scheduler-token

# Node có nhãn, để pod chọn theo nodeSelector:
loopkube-agent ... --node node-1 --cpus 4 --memory 8g --label disk=ssd
```

Một pod không ghi `nodeName`:

```json
{"metadata": {"name": "db"},
 "spec": {"image": "loopdb",
          "resources": {"milliCPU": 500, "memoryBytes": 268435456},
          "nodeSelector": {"disk": "ssd"}}}
```

Không node nào nhận được thì pod nằm lại `Pending`, và status nói lý do theo đúng cách Kubernetes viết:

```json
{"phase": "Pending", "reason": "Unschedulable",
 "message": "0/3 nodes are available: 1 cpu, 1 lease expired, 1 not ready."}
```

## 2. Một vòng của scheduler

1. Lấy các pod chưa có `nodeName` và chưa kết thúc. Pod cũ đi trước (`creationTimestamp`, rồi namespace, rồi tên).
2. Với mỗi pod, **lọc** các node:
   - lease còn mới: heartbeat không cũ quá `--lease-grace`, mặc định 40 s như `node-monitor-grace-period` của Kubernetes;
   - `status.ready`;
   - không bị cordon (`spec.unschedulable`);
   - có mọi nhãn trong `nodeSelector`;
   - còn đủ CPU, memory và pids cho request của pod, sau khi cộng request của các pod đã gán vào node mà chưa kết thúc;
   - chưa đủ `maxPods`.
3. **Chấm điểm** các node còn lại theo mức đầy sau khi đặt pod: trung bình phần trăm CPU và memory đã được request. Chọn node thấp nhất (Kubernetes gọi là `LeastAllocated`). Hòa thì node có tên đứng trước thắng, nên cùng một đầu vào luôn cho cùng một kết quả.
4. Gọi `POST /pods/{name}/binding`.
   - Thành công: ghi pod mới vào bản sao cục bộ, để pod sau trong cùng vòng đã tính phần này.
   - `409`: đếm vào `Conflicts`, vòng sau thử lại.
5. Không node nào nhận: ghi status `Unschedulable` kèm tóm tắt lý do. Chỉ ghi khi lý do đổi, để không sinh một lần ghi mỗi vòng.

Pod kết thúc (`Succeeded`, `Failed`) trả lại phần request của nó: node có chỗ lại ngay, không phải chờ xóa pod.

Mỗi vòng cách nhau tối đa `--resync` (mặc định 1 s). Vòng mới cũng chạy ngay khi watch báo có pod thay đổi.

## 3. Ý chính: API server kiểm lại mọi lần bind

Scheduler làm việc trên **bản sao** của nodes và pods, lấy qua informer. Bản sao đó luôn có thể đã cũ:
- một scheduler khác vừa bind vào cùng node;
- một pod vừa được tạo với `nodeName` có sẵn;
- node vừa bị cordon.

Nếu API server tin lựa chọn của scheduler, hai scheduler cùng thấy "node A còn 1 core" sẽ cùng đặt một pod 1 core vào A. Kết quả là node bị nhận quá sức chứa.

Vì vậy `Bind` trong store chạy **lại đúng hàm** `api.Fit`, trong giao dịch ghi, trên node và các pod **đang lưu**:

```
BEGIN
UPDATE kube_counter SET rv = rv + 1 ... RETURNING rv     ← giữ writer slot của loopdb
SELECT pod; nodeName đã có?                → 409 "already bound"
SELECT node; SELECT mọi pod
api.Fit(node, pods, pod)                   → 409 "does not fit: cpu 600 + 500 > 1000"
UPDATE pod SET nodeName; INSERT event
COMMIT
```

Mọi giao dịch ghi của loopkube bắt đầu bằng một lệnh ghi, nên loopdb xếp chúng nối tiếp nhau ([loopkube 01](01-api-server.md)). Hai lần bind tranh chỗ cuối của một node vì vậy không thể cùng qua: lần sau đọc thấy lần trước.

Hệ quả:
- **Scheduler được phép sai.** Sai thì tốn một `409` và một vòng thử lại, không bao giờ làm node quá tải hay bind một pod hai lần.
- Có thể chạy hai scheduler, khởi động lại scheduler giữa chừng, hay dùng một scheduler đọc bản sao chậm. Ràng buộc vẫn giữ.
- Luật nằm ở **một** chỗ (`fit.go`), nên scheduler và API server không thể hiểu "vừa" theo hai cách khác nhau.

Giá phải trả: mỗi lần bind đọc mọi pod. Với vài trăm pod thì không đáng kể. Với hàng chục nghìn pod thì cần một bảng tổng request theo node, cập nhật cùng giao dịch. Kubernetes chọn cách khác hẳn (mục 6).

Bind cũng xóa lý do `Unschedulable` cũ: pod đã có node thì câu "không node nào nhận" không còn đúng.

## 4. Quyền của scheduler

Danh tính mới `scheduler` trong file token. API server cho nó:
- đọc nodes và pods;
- bind pod;
- ghi status **chỉ của pod chưa bind**, để nói vì sao pod chờ.

Pod đã bind thì status thuộc về agent của node đó. Guard kiểm điều này trên pod đang lưu, trong giao dịch, giống NodeRestriction của B2. Scheduler không tạo, sửa hay xóa được gì. Nó cũng không đọc được secret.

`TestSchedulerRights` thử đủ 8 động từ trên cả 7 loại đối tượng: chỉ đúng 8 tổ hợp được phép.

## 5. Bằng chứng

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| 100 pod lên 3 node, không node nào vượt sức chứa | `TestHundredPodsThreeNodesTwoSchedulers` | 100 pod xin 7000m CPU và 10000 MiB, trên 3 node tổng 8000m và 13 GiB. n1 nhận 46 pod (3430/4000m, 4792/6144 MiB), n2 nhận 28 (1900/2000m), n3 nhận 26 (1670/2000m). Không node nào quá sức chứa, cả ba đều có pod |
| hai scheduler song song, không pod nào bị bind hai lần | cùng test | Hai scheduler chạy cùng lúc: 48 + 52 = 100 lần bind thành công, và 52 + 48 lần `409`. Đọc lại log sự kiện từ đầu: mỗi pod có **đúng một** sự kiện bind |
| pod không node nào chứa nổi ở lại `Pending` kèm lý do | `TestAPodNoNodeFitsStaysPendingWithAReason` | `0/3 nodes are available: 1 cpu, 1 lease expired, 1 not ready.` Lý do chỉ ghi một lần (resourceVersion không đổi qua nhiều vòng). Thêm một node đủ lớn thì pod được bind, và lý do cũ biến mất |

Hai scheduler va nhau ở **mọi** pod (100 lần `409` cho 100 pod). Đó là điều phải có: cả hai cùng thấy một danh sách và tính điểm giống hệt nhau, nên cùng chọn một node cho cùng một pod. Test vẫn đúng chính là vì kiểm tra nằm ở store, không phải nhờ may mắn.

Thêm vào đó:
- `TestBindChecksTheNode`: bind vào node không Ready, bị cordon, không tồn tại, sai hay thiếu nhãn, thiếu CPU, memory hay pids đều bị `409`, và pod vẫn chưa bind. Request được cộng dồn, node đầy đúng mức thì vẫn nhận, pod `Succeeded` trả lại chỗ, `maxPods` đếm cả pod không request gì;
- `TestRacingBindsNeverOvercommit`: 12 lần bind đồng thời, mỗi pod 300m, vào một node 1000m: đúng 3 lần thắng;
- `TestManySchedulersOneTightNode`: 4 scheduler, 10 pod, một node vừa 3 pod: node giữ 3 pod (900m), 7 pod còn lại `Unschedulable`;
- `TestALoneSchedulerNeverConflicts`: một scheduler, 30 pod, 2 node vừa 10 pod mỗi node: 20 bind, **0** lần `409`, 10 pod mỗi node. Scheduler tự tính các bind của chính nó trong cùng vòng;
- `TestBoundPodsAreLeftAlone`: pod đã có node thì scheduler không đụng tới, kể cả khi node còn rộng;
- `TestOlderPodsFirst`: thiếu chỗ thì pod chờ lâu hơn được trước;
- `TestFinishedPodsFreeTheirRoom`: pod xong trả chỗ, pod `Failed` chưa bind không bị xếp;
- `TestChooseTheLeastLoadedNodeThatFits`, `TestLoad`: điểm số, hòa điểm, tóm tắt lý do;
- `TestBinarySchedulesAndSurvivesKill9`: binary thật bind một pod, bị `kill -9`, pod tạo trong lúc không có scheduler được bản mới bind, pod cũ giữ nguyên binding;
- `TestAgentOnLoopbox` (loopbox thật, root): agent chạy với `--cpus 2 --label disk=ssd`. Scheduler đặt pod `placed` (có `nodeSelector`) lên node, agent chạy nó thành container loopbox. Pod `too-big` (4 core) nằm `Unschedulable` với lý do `1 cpu`.

**Mutation testing.** Runner của B1/B2 có thêm 34 mutant cho B3:
- `Fit`: bỏ từng điều kiện (Ready, cordon, nhãn, giá trị nhãn, CPU, memory, pids, `maxPods`), không cộng dồn request, từ chối node đầy vừa đúng, pod đã xong vẫn giữ chỗ, cộng cả pod của node khác, tóm tắt không xếp theo số lượng;
- store: bind không kiểm `Fit`, bind vào node không tồn tại, giữ lý do `Unschedulable` sau khi bind;
- quyền: scheduler ghi status pod đã bind, scheduler làm được mọi thứ, file token không nhận `scheduler`;
- scheduler: bỏ kiểm lease, coi heartbeat nào cũng mới, chọn node đầy nhất, hòa thì về node cuối, điểm bỏ qua memory hay request của chính pod, điểm theo số pod sai, xếp lại pod đã bind, xếp pod đã xong, quên các bind của chính mình trong vòng, ghi lại lý do mỗi vòng, không ghi lý do, pod mới trước, không bao giờ đọc nodes;
- agent: không đặt nhãn node.

Kết quả là **34/34**. Hai điều học được trên đường:
- Lần chạy đầu có hai test chập chờn: một test tạo pod rồi mới đánh dấu `Failed` (scheduler kịp bind ở giữa), một test kiểm pod `ok` trước khi nó kịp được bind trong cùng vòng. Mutant "bắt được" nhờ test chập chờn thì không chứng minh gì, nên sau khi sửa hai test, cả 34 mutant được chạy lại từ đầu.
- Mutant "xếp lại pod đã bind" ban đầu sống, vì mọi test đều đặt pod đã bind vào node đầy: scheduler chỉ thử ghi status (bị `403`) chứ không gọi bind. Test `TestBoundPodsAreLeftAlone` đặt pod lên một node còn rộng và đòi 0 lần bind, 0 lần `409`.

## 6. So với Kubernetes

| | loopkube | Kubernetes |
|---|---|---|
| ai giữ ràng buộc sức chứa | API server, trong giao dịch bind | không ai ở lúc bind; kubelet từ chối khi nhận pod (pod `Failed` với lý do `OutOfcpu`) |
| nhiều scheduler | chạy được, an toàn, va nhau nhiều | leader election: chỉ một bản hoạt động. Nhiều scheduler *khác tên* (profile) có thể làm quá tải node, đúng như trên |
| bản sao của scheduler | informer + ghi lại bind của chính mình | informer + "assume cache": coi pod là đã bind trước khi API server trả lời |
| lọc | Ready, cordon, nodeSelector, CPU/memory/pids, maxPods, lease | hàng chục plugin: affinity, taint/toleration, topology spread, volume, port... |
| chấm điểm | LeastAllocated, hòa thì theo tên | nhiều plugin có trọng số; mặc định cũng là LeastAllocated |
| ưu tiên, giành chỗ | không có | `PriorityClass`, preemption |

Kubernetes không kiểm sức chứa lúc bind là có lý do: etcd không có giao dịch đọc nhiều khóa rồi ghi một cách rẻ, và một cụm có thể có 150.000 pod. Cái giá là có một khoảng lúc pod đã bind nhưng kubelet không chạy được. loopkube nhỏ hơn và loopdb có giao dịch thật, nên chọn cách đơn giản hơn: không bao giờ bind một thứ không vừa.

## 7. Giới hạn còn lại

- Request bằng limit (pod "Guaranteed"). Chưa có overcommit có chủ ý (request nhỏ hơn limit).
- Không có affinity, taint, preemption.
- Lease cũ chỉ làm scheduler ngừng đặt pod mới lên node. Đánh dấu node `NotReady` và dời pod đi là việc của node lifecycle controller ở B4.
- Nhãn node do agent đặt khi tạo Node. Đổi nhãn sau đó là việc của admin (sửa Node).
- Thời gian `creationTimestamp` tính bằng giây, nên thứ tự "cũ trước" chỉ chính xác tới giây. Các pod tạo trong cùng giây xếp theo tên.
