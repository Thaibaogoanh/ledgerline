# loopkube 04: Controller — ReplicaSet, StatefulSet, Job, node lifecycle, và vì sao pod có dữ liệu không được dời đi

[Mục lục tài liệu](../README.md) · [loopkube 03](03-scheduler.md) · [loopbox 08 (volume)](../loopbox/08-volumes.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- kiểu dữ liệu và kiểm tra: [workload.go](../../loopkube/internal/api/workload.go) (`ReplicaSetSpec`, `StatefulSetSpec`, `PodVolume`, `NodeNameKey`);
- controller manager: [manager.go](../../loopkube/internal/controller/manager.go), [replicaset.go](../../loopkube/internal/controller/replicaset.go), [job.go](../../loopkube/internal/controller/job.go), [statefulset.go](../../loopkube/internal/controller/statefulset.go), [nodes.go](../../loopkube/internal/controller/nodes.go), binary [cmd/loopkube-controller-manager](../../loopkube/cmd/loopkube-controller-manager/main.go);
- volume trên node: `volumes` và `holdVolumes` trong [agent.go](../../loopkube/internal/agent/agent.go), `--volume` trong [runtime.go](../../loopkube/internal/agent/runtime.go);
- ghim node theo tên: [fit.go](../../loopkube/internal/api/fit.go);
- danh tính `controller`: `controllerRights` trong [auth.go](../../loopkube/internal/apiserver/auth.go).

Test:
- [job_test.go](../../loopkube/internal/controller/job_test.go): Job (§10);
- [controller_test.go](../../loopkube/internal/controller/controller_test.go): loopdb thật, API server thật, test tự đóng vai agent và scheduler để điều khiển chính xác lúc nào node im lặng, lúc nào pod Ready;
- `TestPodVolumes`, `TestVolumesWaitForOrphansToGo` trong [agent_test.go](../../loopkube/internal/agent/agent_test.go);
- `TestBindChecksTheNode`, `TestPodSpecIsValidated` trong [store_test.go](../../loopkube/internal/store/store_test.go);
- `TestControllerRights` trong [auth_test.go](../../loopkube/internal/apiserver/auth_test.go);
- `TestControllersOnLoopbox` trong [cluster_test.go](../../loopkube/cmd/loopkube-agent/cluster_test.go): hai agent thật, loopbox thật, root.

Tới B3, ai muốn có pod thì phải tự tạo từng pod, và pod chết là mất. B4 thêm các vòng lặp giữ cho cụm *khớp với mong muốn*: "luôn có 4 pod web", "luôn có `db-0` với dữ liệu của nó", "node im lặng thì đánh dấu và dời pod đi".

## 1. Dùng thế nào

```bash
# Token của controller manager, trong file token của API server:
printf '%s' "$CTL_TOKEN" | sha256sum | awk '{print $1" controller"}' >> tokens

loopkube-controller-manager --api http://10.0.0.1:6443 --token-file /etc/loopkube/controller-token \
    --lease-grace 40s --evict-after 5m

# Volume của pod nằm dưới thư mục này trên mỗi node:
loopkube-agent ... --volume-root /var/lib/loopkube/volumes
```

Một ReplicaSet:

```json
{"metadata": {"name": "web"},
 "spec": {"replicas": 4,
          "selector": {"app": "web"},
          "template": {"labels": {"app": "web"},
                       "spec": {"image": "web", "resources": {"milliCPU": 100}}}}}
```

Một StatefulSet:

```json
{"metadata": {"name": "db"},
 "spec": {"replicas": 3,
          "volumeMount": "/data",
          "template": {"labels": {"app": "db"},
                       "spec": {"image": "loopdb", "readinessProbe": {"exec": ["loopdb-ready"]}}}}}
```

Nó cho ra pod `db-0`, `db-1`, `db-2`. Mỗi pod có volume riêng `data-db-<i>`, gắn vào `/data`, nằm ở `<volume-root>/default/data-db-<i>` trên node của pod.

API server từ chối ngay những spec vô nghĩa:
- `replicas` âm;
- template ghi sẵn `nodeName`;
- `restartPolicy` khác `Always`, giống Kubernetes: pod của controller được thay, không phải chạy lại mãi tại chỗ theo policy;
- ReplicaSet không có selector, hoặc selector không khớp nhãn của template;
- StatefulSet có `volumeMount` trùng một volume của template, hoặc template tự dùng khóa ghim `loopkube/node-name`;
- tên StatefulSet không phải DNS label hoặc dài hơn 50 ký tự (còn chỗ cho `-<ordinal>` và tiền tố `data-`).

## 2. Một vòng của controller manager

Controller manager giữ bản sao (informer) của nodes, pods, replicasets và statefulsets. Mỗi vòng, sau khi đồng bộ, nó chạy bốn vòng lặp:

1. **ReplicaSet.** Pod thuộc về ReplicaSet chỉ qua `ownerReference` có `controller: true`. Pod người khác tạo, dù nhãn khớp, không bị nhận làm con: Kubernetes có "adopt", loopkube giữ quyền sở hữu rõ ràng.
   - Pod đã xong (`Succeeded`/`Failed`) bị xóa để thay.
   - Thiếu thì tạo `<rs>-<5 ký tự ngẫu nhiên>`, dùng bảng chữ của Kubernetes (không nguyên âm, không ký tự dễ nhầm).
   - Thừa thì xóa pod ít hữu ích nhất trước: chưa bind, rồi chưa Ready, rồi mới nhất.
   - Ghi `status.replicas`, `readyReplicas`, `observedGeneration`.
2. **StatefulSet** (phần 3).
3. **Node lifecycle** (phần 4).
4. **Garbage collection.** Pod có owner không còn tồn tại thì bị xóa. Xóa ReplicaSet là xóa pod của nó.

Ba nguyên tắc chung cho mọi lần ghi:
- **Xóa kèm `resourceVersion`.** Controller chỉ xóa đúng phiên bản pod nó đã nhìn thấy. Pod đã đổi trong lúc đó thì `409`, và vòng sau xét lại.
- **Đọc lại trước khi làm việc không đảo ngược được.** Bản sao có thể chậm. Trước khi xóa pod vì "owner không còn", controller `GET` owner thêm lần nữa. Trước khi dời pod khỏi node, nó `GET` node thêm lần nữa.
- **Status chỉ ghi khi đổi.** Nhờ vậy không có vòng ghi rỗng làm tăng `resourceVersion` mãi.

## 3. StatefulSet: tên cố định, thứ tự, ghim node

- **Tên cố định:** `db-0`, `db-1`... Pod bị xóa thì được tạo lại với *cùng tên* và cùng volume.
- **Theo thứ tự, mỗi lần một pod:** `db-i` chỉ được tạo khi `db-0` ... `db-(i-1)` đều Running và Ready. Bản sao database chỉ nên nhập cụm khi primary đã lên. Giảm số lượng thì xóa ordinal cao nhất trước, mỗi vòng một pod.
- **Ghim node.** Volume là thư mục trên một node cụ thể, nên khi `db-i` đã được bind vào node X thì mọi `db-i` về sau phải về X.
  - Controller ghi chốt vào `status.nodes["i"] = X` **trước** khi tạo pod từ chốt đó. Vì vậy không bao giờ có pod mới đi ra mà chưa bị ghim chỉ vì chốt chưa kịp lưu.
  - Pod mới mang `nodeSelector: {"loopkube/node-name": "X"}`.
  - Khóa này khớp với **tên** node, không phải nhãn. Một node tự gắn nhãn `loopkube/node-name=X` không lấy được pod của X: `TestBindChecksTheNode` có đúng node giả mạo đó. Luật nằm trong `api.Fit`, nên scheduler và giao dịch bind của API server (B3) đều giữ nó.

**Pod của StatefulSet không bao giờ bị dời khỏi node mất liên lạc.** Node "im lặng" chỉ có nghĩa là API server không nghe thấy nó. Rất có thể node vẫn sống, chỉ bị cắt mạng, và `db-0` cũ vẫn đang chạy và ghi. Nếu tạo `db-0` thứ hai ở nơi khác thì có hai primary cùng ghi (split brain). Ở đây, chọn an toàn hơn sẵn sàng: `db-0` chờ. Kubernetes cũng làm vậy. Admin biết chắc node đã chết thì tự xóa pod và chuyển dữ liệu.

## 4. Node lifecycle

| Điều kiện | Hành động |
|---|---|
| heartbeat cũ hơn `--lease-grace` (mặc định 40 s, `node-monitor-grace-period` của Kubernetes) | node `ready: false`, ghi `notReadySince` và `message: "lease expired: no heartbeat since ..."`. Scheduler thôi đặt pod lên đó |
| `NotReady` lâu hơn `--evict-after` (mặc định 5 phút, eviction timeout mặc định của Kubernetes) | đọc lại node; vẫn `NotReady` thì xóa pod trên node, **trừ** pod StatefulSet. ReplicaSet tạo pod thay, scheduler đặt lên node khác |
| agent gia hạn lease | agent ghi lại toàn bộ status của node, nên `ready: true` và `notReadySince` mất đi. Controller để yên |

Controller manager từ chối `--evict-after` nhỏ hơn `--lease-grace`. Thời gian ở đây so giữa hai đồng hồ (heartbeat của agent, giờ của controller), nên grace phải lớn hơn hẳn độ lệch đồng hồ.

**Khi agent quay lại.** Các container của pod đã bị dời vẫn đang chạy trên node. Agent thấy pod của chúng không còn và xóa chúng (B2).

Có một khe hở cần chặn. Agent có thể chưa xóa được container cũ (loopbox lỗi), trong khi pod mới dùng chung volume đang chờ chạy. Khi đó agent **không khởi động bất kỳ pod nào có volume** trong vòng đó (`holdVolumes`), vì container cũ có thể vẫn đang ghi vào cùng dữ liệu. `TestVolumesWaitForOrphansToGo` kiểm đúng trường hợp này.

## 5. Volume trên node

- Pod khai `volumes: [{name, mountPath, readOnly}]`. Agent tạo `<volume-root>/<namespace>/<name>` (quyền 0700), rồi gọi `loopbox run --volume HOST:DIR[:ro]` (B4a: `nosuid,nodev`, đường tới DIR đi từng thành phần và từ chối symlink).
- Tên volume và namespace phải là DNS label, kiểm ở API server **và** ở agent trước khi ghép đường dẫn. Một tên như `../../etc` không bao giờ thành đường dẫn trên node.
- Volume tồn tại qua các lần xóa pod. Đó là toàn bộ ý nghĩa của nó: `db-0` mới đọc lại dữ liệu của `db-0` cũ. Chưa có cách tự xóa volume khi giảm StatefulSet (Kubernetes cũng giữ PVC mặc định).

## 6. Quyền của controller

| Tài nguyên | Được làm |
|---|---|
| nodes | đọc, ghi status |
| replicasets, statefulsets, jobs | đọc, ghi status (không sửa spec: đó là mong muốn của người dùng) |
| pods | đọc, tạo, xóa (không sửa, không bind, không ghi status: đó là việc của scheduler và agent) |
| secrets và mọi thứ khác | không |

`TestControllerRights` kiểm cả bảng; `TestControllerCannotReadSecrets` kiểm một lần từ chối thật qua HTTP.

## 7. Bằng chứng

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| xóa pod → controller tạo lại đúng số lượng | `TestReplicaSetKeepsItsCount` | 3 pod; xóa một → 3 pod, tên mới; một pod `Failed` → được thay; scale 5 rồi 1; status `1/1 ready` ở đúng `generation` 3 |
| dừng agent của một node → pod stateless sang node khác, `db-0` chờ | `TestControllersOnLoopbox` (loopbox thật, 2 agent) | `db-0` trên node-1 cùng 2 pod web, node-2 có 2 pod web. `kill -9` agent node-1 → node-1 `NotReady` → 2 pod web bị dời, 4 pod web chạy trên node-2. `db-0` vẫn cùng uid, vẫn bound node-1, container cũ vẫn chạy. Agent quay lại: node Ready, nhận lại container `db-0`, xóa 2 container web cũ (còn đúng 1 container trên node-1) |
| không bao giờ có hai `db-0` cùng chạy | cùng test | một goroutine đọc `loopbox ps`/`state` của **cả hai** node mỗi 100 ms suốt test, đếm container đang chạy thuộc mọi uid từng mang tên `db-0`: tối đa **1** cùng lúc, qua 2 đời `db-0` |
| volume theo pod, dữ liệu còn sau khi tạo lại | cùng test | xóa `db-0` → `db-0` mới (uid khác) về đúng node-1, `restartCount` 0. `/data/log` trên node chứa `started\nstarted\n`: lần chạy thứ hai thấy dữ liệu của lần thứ nhất |

Kế hoạch ban đầu muốn kiểm "không bao giờ hai `db-0`" bằng file khóa (`flock`) trong volume. Busybox tĩnh trong máy test không có applet `flock`. Vì thế test kiểm thẳng ở nguồn: hỏi loopbox trên cả hai node xem có bao nhiêu container `db-0` đang chạy. Cách này còn mạnh hơn file khóa. File khóa chỉ bắt được hai bản cùng chạy *trên một node* (`flock` không qua máy khác), còn ở đây hai node là hai thư mục state riêng của loopbox.

Test chạy 3 lần liên tiếp trong WSL (root): mỗi lần 6–8 s, không còn sót cgroup, tiến trình hay thư mục tạm.

Thêm vào đó:
- `TestStatefulSetOrderedPinnedWithVolumes`:
  - `db-1` không xuất hiện khi `db-0` chưa Ready; `db-2` không xuất hiện khi `db-1` Running mà chưa Ready;
  - chốt `{0: n1, 1: n2}` được ghi;
  - `db-0` tạo lại mang selector ghim n1 và volume `data-db-0`; bind vào n2 bị `409`;
  - giảm về 1 thì `db-2` đi trước `db-1`.
- `TestNodeLifecycle`: node mất lease → `NotReady` với lý do; node có lease mới không bị đụng; sau `evict-after`, pod của ReplicaSet và pod trần bị xóa (đúng 2), `db-0` ở lại; agent gia hạn → `Ready`, `notReadySince` trống.
- `TestEvictionReadsTheNodeAgain`: bản sao nói `NotReady` nhưng node đã quay lại → không dời pod.
- `TestGarbageCollectionReadsTheOwnerAgain`: một manager chưa thấy ReplicaSet nào (bản sao chậm) không xóa pod của nó.
- `TestDeletingAnOwnerDeletesItsPods`: xóa ReplicaSet → pod của nó đi, pod không có owner ở lại.
- `TestScaleDownRemovesTheLeastUsefulFirst`: thứ tự chưa bind → chưa Ready → mới → cũ.
- `TestPodVolumes`: agent tạo thư mục, truyền mount đúng (cả `readOnly`), dữ liệu còn lại sau khi pod bị xóa.

**Mutation testing.** Runner của B1–B3 có thêm 48 mutant cho B4:
- api: khóa ghim bị đọc như nhãn; bỏ từng luật kiểm tra (tên volume, đường mount, volume trùng, `replicas` âm, template ghi `nodeName`, `restartPolicy` khác `Always`, selector thiếu hay không khớp, template tự ghim, `volumeMount` trùng); pod không kiểm volume; tên StatefulSet dài;
- quyền: file token không nhận `controller`, controller sửa được pod, controller sửa được spec của ReplicaSet;
- agent: bỏ mount, mount luôn ghi được, không kiểm tên volume, không giữ pod có volume khi còn container mồ côi, bỏ `:ro` trong lệnh loopbox;
- ReplicaSet: giữ pod đã xong, không bao giờ giảm, tạo thừa một pod, đảo từng tiêu chí chọn pod để xóa, status không đếm Ready;
- StatefulSet: không ghim, ghim lại, pod mới không mang chốt, không có volume, không chờ Ready, không giảm, giữ pod đã xong, ghi status sau khi tạo pod, map selector dùng chung với template;
- chung: `ownerReference` thiếu `controller`, xóa không kèm `resourceVersion`, ordinal nhận số có `0` đứng đầu;
- node lifecycle và GC: không bao giờ `NotReady`, dời pod ngay, tin bản sao của node, dời pod StatefulSet, dời pod của node khác, GC tin bản sao, GC coi owner mới cùng tên là owner cũ, không bao giờ GC.

Lần chạy đầu: 35 bị bắt, 7 sống, 5 viết sai (không biên dịch). Mỗi mutant sống chỉ ra một test còn thiếu, và đã được bổ sung:
- tên StatefulSet 51 ký tự;
- agent tự từ chối tên volume xấu, không tin API server (`TestVolumeNamesAreCheckedOnTheNode`);
- dòng lệnh `loopbox create` có `:ro` (`TestCreateArgs`; phần dựng dòng lệnh được tách ra thành `createArgs` để test được);
- `db-0` `Failed` được tạo lại, cùng tên, cùng chốt;
- xóa bằng bản sao cũ thì không xóa (`TestDeleteNeedsTheVersionItSaw`);
- `TestOrdinal`;
- pod trên node khỏe không bị dời;
- ReplicaSet xóa rồi tạo lại cùng tên là owner mới (`TestGarbageCollectionGoesByUID`).

Kết quả là **45/48**. Ba mutant còn lại tương đương về hành vi:
- "ghim lại" (ghi đè chốt bằng node đang bind): pod đã ghim không thể bind sang node khác, vì `Fit` chặn trong giao dịch, nên node bind và chốt không bao giờ khác nhau;
- "map selector dùng chung": template được giải mã mới mỗi vòng, mỗi vòng tạo nhiều nhất một pod, nên sửa chung map không lọt ra ngoài;
- "dời pod ngay" (bỏ kiểm `evict-after` ở vòng ngoài): `evict` đọc lại node và kiểm lại mốc đó, nên vòng ngoài chỉ tiết kiệm một lần `GET`. Mutant bỏ lần kiểm *bên trong* thì bị bắt (`TestEvictionReadsTheNodeAgain`, `TestNotReadyIsNotEvictedBeforeItsTime`).

## 8. So với Kubernetes

| | loopkube | Kubernetes |
|---|---|---|
| quyền sở hữu | chỉ qua `ownerReference` | `ownerReference`, nhưng ReplicaSet "adopt" pod mồ côi có nhãn khớp |
| ReplicaSet vs Deployment | chỉ có ReplicaSet | Deployment tạo ReplicaSet mới cho mỗi phiên bản, rolling update |
| volume | thư mục trên node, tạo khi pod chạy, ghim pod theo tên node | PVC/PV, StorageClass, local PV ghim bằng node affinity, hoặc volume mạng gắn sang node khác được |
| StatefulSet | tạo/xóa theo thứ tự, một pod mỗi lần | như vậy (`OrderedReady`), thêm `Parallel`, rolling update, `partition` |
| pod của node mất liên lạc | pod thường bị xóa sau `evict-after`; pod StatefulSet ở lại | taint `node.kubernetes.io/unreachable` + toleration 300 s; pod StatefulSet ở lại (cần force delete) |
| Job | một pod chưa xong mỗi job, `backoffLimit`, `Complete`/`Failed` | thêm `completions`, `parallelism`, `activeDeadlineSeconds`, `ttlSecondsAfterFinished`, pod failure policy |
| garbage collection | xóa ngay khi owner mất (foreground đơn giản) | background/foreground/orphan, finalizer |
| xóa an toàn | luôn kèm `resourceVersion`, đọc lại trước khi xóa vì owner/node | precondition uid/resourceVersion tùy controller |

Kubernetes tách node lifecycle thành taint và toleration để mỗi pod tự chọn chờ bao lâu. loopkube dùng một mốc chung, vì cụm nhỏ và chỉ có hai loại pod: có dữ liệu thì không dời, không có dữ liệu thì dời.

## 9. Giới hạn còn lại

- Không có Deployment, rolling update: đổi template chỉ áp cho pod tạo sau.
- Volume không có quota, không tự dọn khi giảm StatefulSet, không chuyển được sang node khác. Node chết thật thì dữ liệu chờ admin.
- Chỉ một controller manager được chạy: chưa có leader election. Hai bản cùng chạy không làm hỏng dữ liệu, vì mọi lần xóa kèm `resourceVersion` và mọi lần tạo trùng tên bị `409`. Nhưng ReplicaSet có thể tạm vượt số lượng (hai bản cùng tạo tên ngẫu nhiên khác nhau), rồi vòng sau xóa bớt.
- Thời gian so giữa hai đồng hồ: lệch đồng hồ lớn hơn `lease-grace` làm node bị coi là mất.

## 10. Job (thêm ở C2)

**Vì sao có.** Lần chạy chaos đầu tiên của C2 ([ops 02](../ops/02-chaos-on-loopkube.md)) có sự cố "node mất hẳn". Node ở `NotReady` quá `evict-after`, nên node lifecycle xóa mọi pod không thuộc StatefulSet trên node. Pod `ledger-publish` khi đó là một pod trần, không có owner, và không gì tạo lại nó. Việc publish dừng ở giữa, và báo cáo cuối không bao giờ đủ số. Kubernetes có đúng hành vi này, nên ở đó việc chạy một lần được đặt trong `Job`, không đặt trong pod trần.

**Luật** (`reconcileJobs` trong [job.go](../../loopkube/internal/controller/job.go)):

| Trạng thái pod của job | Hành động |
|---|---|
| có pod `Succeeded` | job `Complete`; pod chưa xong khác (nếu có) bị xóa |
| số pod `Failed` > `backoffLimit` (mặc định 6, như Kubernetes) | job `Failed`; pod chưa xong khác bị xóa |
| không có pod chưa xong | tạo một pod `<job>-<5 ký tự>` từ template |
| job đã `Complete`/`Failed` | không làm gì nữa, kể cả khi pod của nó bị xóa |

- Template phải có `restartPolicy` `OnFailure` hoặc `Never`, vì pod `Always` không bao giờ xong. Với `OnFailure`, agent khởi động lại container tại chỗ, nên pod không bao giờ `Failed` và `backoffLimit` không bị tính. Với `Never`, mỗi lần thất bại là một pod `Failed` mới.
- Pod đã xong được giữ lại: log của nó là kết quả, và số pod `Failed` là bộ đếm của `backoffLimit`. Xóa job thì garbage collection xóa pod của nó.
- **Một pod có thể chạy hai lần.** Pod bị dời khỏi node mất liên lạc có thể vẫn đang chạy ở đó, và job đã tạo pod thay. Kubernetes nói rõ điều này trong tài liệu Job: công việc phải chạy lại được. Ở Ledgerline, `publish` gửi cùng ID execution theo seed, và cổng idempotency của sổ cái chặn bản trùng.

Test: `TestJobReplacesALostPodThenCompletesOnce`, `TestJobFailsPastItsBackoffLimit`, `TestBackoffLimitZeroFailsAtTheFirstFailure`, `TestACompleteJobStopsItsOtherPods`, `TestAJobPodEvictedFromALostNodeIsReplaced` (đúng tình huống chaos tìm ra), `TestDeletingAJobDeletesItsPods`. API server từ chối job có `restartPolicy: Always`, `backoffLimit` âm hoặc `nodeName` trong template (`TestPodSpecIsValidated`). Mutation 15/15.
