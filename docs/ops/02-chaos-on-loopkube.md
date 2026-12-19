# ops 02: Chaos trên loopkube: sáu loại sự cố trong lúc settle, và lỗ hổng mà nó tìm ra

[Mục lục tài liệu](../README.md) · [ops 01 (Ledgerline trên loopkube)](01-ledgerline-on-loopkube.md) · [ledger 03 (chaos tiến trình)](../ledger/03-chaos-testing.md) · [loopkube 04 §10 (Job)](../loopkube/04-controllers.md) · [Kế hoạch giai đoạn 6](00-plan-loopbox-loopkube.md)

Code:
- lịch sự cố, sáu loại sự cố, bộ giám sát "một writer": phần `chaos` trong [demo.sh](../../deploy/loopkube/demo.sh);
- publisher gửi lại tới khi có ACK, giới hạn tốc độ: [Publisher.java](../../ledger/src/main/java/dev/ledgerline/Publisher.java);
- Job (thêm vì chaos): [job.go](../../loopkube/internal/controller/job.go);
- job CI `ledgerline / on loopkube (root)` chạy với `CHAOS_SEED=1 CHAOS_ROUNDS=3`.

Test:
- [PublisherTest.java](../../ledger/src/test/java/dev/ledgerline/PublisherTest.java): bản trùng vẫn giữ thứ tự lần đầu, kết nối mới sau mỗi lỗi, backoff 50 ms → 1 s rồi bỏ cuộc, nhịp gửi tính từ lúc bắt đầu;
- [job_test.go](../../loopkube/internal/controller/job_test.go): 6 test, mutation 15/15;
- chính `demo.sh` trong CI.

[ledger 03](../ledger/03-chaos-testing.md) giết **tiến trình** (database, broker, worker) và để test tự khởi động lại chúng. Ở C2, không ai khởi động lại gì bằng tay: cụm phải tự hồi phục. Sự cố giờ nằm ở cả các tầng mà ledger 03 không có: container, cgroup, node agent, node, control plane.

## 1. Chạy thế nào

```bash
sudo env CHAOS_SEED=1 CHAOS_ROUNDS=3 LOOPBOX=... (như ops 01) \
     unshare -n sh -c 'ip link set lo up && exec deploy/loopkube/demo.sh'
```

Bước 40 (2 worker settle, publisher gửi 3000 execution với 100 execution/s) chạy cùng lúc với `CHAOS_ROUNDS` vòng. Mỗi vòng có đủ sáu loại sự cố, thứ tự xáo trộn. Seed quyết định ba thứ: thứ tự, nạn nhân (số thứ tự trong danh sách pod đang chạy, sắp theo tên) và khoảng nghỉ (1,5–4 s). Không có `LEDGER_JARS` thì sự cố chỉ đánh vào loopdb và loopmq; cách này chạy được trong WSL để thử phần chaos.

## 2. Sáu loại sự cố

| Sự cố | Cách gây ra | Cái gì phải cứu |
|---|---|---|
| `delete-pod` | `loopctl delete pod` một pod bất kỳ: loopdb-0, loopmq-0, worker, publisher | ReplicaSet, StatefulSet hoặc Job tạo pod mới; agent xóa container cũ trước khi chạy pod mới có volume |
| `kill-process` | `kill -9` từ host vào một tiến trình **trong** container (tìm trong `cgroup.procs` theo `comm`): `loopdb-server` hoặc `loopdb-tls`, `loopmq-broker`, `java` | container thoát; agent khởi động lại theo `restartPolicy` với backoff. Với loopdb, sidecar chết kéo theo loopdb (`Pdeathsig`), loopdb chết kéo theo sidecar (ops 01 §4) |
| `oom` | hạ `memory.max` của cgroup một pod Java xuống 8M lúc đang chạy | kernel OOM-kill ngay trong lần ghi (`memory.events` báo `oom_kill`); agent ghi `OOMKilled`, tạo container mới với giới hạn đúng của spec |
| `kill-agent` | `kill -9` node agent, chạy lại sau 0–1 s | agent mới nhận lại container đang chạy (B2), không tạo trùng. Proxy Service nằm trong agent, nên mọi kết nối qua Service đứt trong lúc đó |
| `node-loss` | `kill -9` agent **và** `cgroup.kill` mọi container (init cùng mọi tiến trình con, netns của pod mất theo), sau 12 s mới chạy lại agent | `lease-grace` 4 s → node `NotReady`; `evict-after` 6 s → pod không thuộc StatefulSet bị xóa; ReplicaSet và Job tạo pod thay; pod chờ node Ready lại. loopdb-0 và loopmq-0 không bị dời: chúng chờ chính node của mình |
| `control-plane` | `kill -9` API server hoặc loopdb của control plane, chạy lại sau 0–1 s | API server trả `503` khi DB chết rồi tự kết nối lại; agent, scheduler, controller thử lại; container đang chạy không bị ảnh hưởng |

`lease-grace 4s` và `evict-after 6s` ngắn hơn rất nhiều so với mặc định (40 s, 5 phút), để một lần node-loss đi hết vòng đời node trong vài giây.

**Một writer cho mỗi store.** Cả loopdb và loopmq đều không khóa thư mục dữ liệu. Hai bản `loopdb-0` cùng chạy sẽ cùng ghi một file, và đó là hỏng dữ liệu thật. Trong suốt lần chạy, một vòng lặp nền đọc `cgroup.procs` của mọi container mỗi 100 ms. Nếu có lúc nào hơn một tiến trình `loopdb-server` hoặc `loopmq-broker`, lần chạy thất bại. Đây là lời hứa của StatefulSet (không có hai bản) cộng với `holdVolumes` của agent (B4b), được kiểm từ ngoài, trên tiến trình thật.

## 3. Kết quả (CI, 2026-12-19, run 50508006830, ubuntu-24.04, seed 1, 3 vòng)

```
== chaos, seed 1: 3 rounds of every fault, in an order and with victims the seed fixes
  t+  0s oom           memory.max of ledger-worker-5w22x lowered to 8M: oom_kill=3
  t+  5s kill-agent    kill -9 agent, restarted
  t+  8s control-plane kill -9 cpdb (control plane), restarted
  t+ 12s delete-pod    deleted pod ledger-worker-5w22x
  t+ 15s node-loss     node-1 down for 12s: ready=false
  t+ 30s kill-process  kill -9 loopdb-tls (host pid 10951) in loopdb-0
  t+ 34s kill-agent    kill -9 agent, restarted
  t+ 37s kill-process  kill -9 loopdb-tls (host pid 12004) in loopdb-0
  t+ 40s node-loss     node-1 down for 12s: ready=false
  t+ 53s control-plane kill -9 apiserver (control plane), restarted
  t+ 57s delete-pod    deleted pod loopmq-0
  t+ 60s oom           memory.max of ledger-publish-z2d6h lowered to 8M: oom_kill=3
  t+ 63s delete-pod    deleted pod ledger-worker-qkcmg
  t+ 65s node-loss     node-1 down for 12s: ready=false
  t+ 79s oom           memory.max of ledger-publish-m72dq lowered to 8M: oom_kill=3
  t+ 82s kill-process  kill -9 loopmq-broker (host pid 19644) in loopmq-0
  t+ 85s kill-agent    kill -9 agent, restarted
  t+ 89s control-plane kill -9 apiserver (control plane), restarted
faults done in 92s: delete-pod=3 kill-process=3 oom=3 kill-agent=3 node-loss=3 control-plane=3

== after the faults: everything comes back by itself
loopdb-0         ready after 0s (restarts 4)
loopmq-0         ready after 18s (restarts 2)
ledger-publish   Complete after 3s (pods: 1 succeeded, 0 failed)
ledger-worker   2/2

== 50 report
report 1: journal: TRADE=1298 ...  [expected 3000 executions settled, found 1298]
journal: TRADE=3000 REJECTED=0
invariants: OK
one loopdb-server and one loopmq-broker at most, sampled every 100 ms: ok
checked 193 processes: ok   (mật khẩu không có trong cmdline/environ)
```

Đọc kết quả:
- **18 sự cố trong 92 s**, mỗi loại 3 lần. Không pod nào phải khởi động lại bằng tay, không lệnh sửa nào được chạy.
- **Đủ và đúng từng execution:** `TRADE=3000`, `REJECTED=0`, `invariants: OK`. Bất biến gồm: tổng bút toán của mỗi tài sản bằng 0; số dư lưu sẵn khớp tổng bút toán; không khách hàng nào âm. `event_id` là khóa chính của journal, nên 3000 dòng nghĩa là mỗi execution đúng một lần, dù publisher đã gửi lại và hai worker đã đọc trùng.
- **Publisher bị đánh 3 lần** mà vẫn xong: OOM ở `z2d6h` lúc t+60 (khởi động lại tại chỗ); `z2d6h` mất trong lần node mất lúc t+65 (bị dời), Job tạo `m72dq`; OOM ở `m72dq` lúc t+79 (đó là `RESTARTS 1` của nó). Job ghi `1 succeeded, 0 failed`. `restartPolicy: OnFailure` làm OOM thành khởi động lại tại chỗ, không thành pod `Failed`.
- **Không lúc nào có hai writer** trên loopdb hay loopmq, kể cả qua 3 lần node mất và 2 lần xóa pod StatefulSet.
- **Seed lặp lại được:** run trước đó (c7e67f8, cùng seed 1) có đúng chuỗi 18 loại sự cố theo cùng thứ tự và cùng khoảng nghỉ. Nạn nhân cụ thể khác vì tên pod sinh ngẫu nhiên (seed chọn số thứ tự trong danh sách đã sắp xếp), và khác vì lúc đó thứ tự của cụm đã khác.
- `loopmq-0 ready after 18s`: sự cố cuối cùng đánh vào loopmq lúc t+82 s, và agent cũng bị giết lúc t+85 s, nên lần khởi động lại chờ hết backoff.

## 4. Lỗ hổng chaos tìm ra: pod trần không sống sót khi node mất

Lần chạy đầu tiên (c7e67f8) đỏ:

```
pod ledger-publish: not Succeeded after 600s (phase ready restarts reason: - false 0 -)
```

Pod `ledger-publish` không còn tồn tại. Chuỗi sự việc:
1. `node-loss` lúc t+15 s: node `NotReady` sau 4 s, và 6 s sau đó node lifecycle xóa mọi pod không thuộc StatefulSet trên node (B4b).
2. Worker thuộc ReplicaSet, nên được tạo lại. `ledger-publish` là pod trần: không owner, không ai tạo lại.
3. Publisher đã gửi được một phần, phần còn lại không bao giờ được gửi. Worker settle xong phần đã có rồi ngồi chờ (`applied=896 duplicates=50 ... recoveries=4`, không đổi suốt 10 phút).

Sổ cái **không sai**: không có execution nào bị áp dụng hai lần hay áp dụng sai. Nhưng hệ thống không hoàn thành việc. Kubernetes có đúng hành vi này: eviction xóa pod, và chỉ controller mới tạo lại. Vì vậy việc chạy một lần ở Kubernetes đi qua `Job`.

**Sửa:** loopkube có thêm `Job` ([loopkube 04 §10](../loopkube/04-controllers.md)): một pod chưa xong cho mỗi job, pod bị xóa hay bị dời thì có pod thay, `Complete`/`Failed` một lần rồi thôi. Cả bốn bước chạy một lần (migrate, fund, publish, report) đều thành Job. Chaos giờ được phép xóa cả pod publisher.

Bài học giống [ledger 03 §4](../ledger/03-chaos-testing.md): test chỉ thấy lỗi khi sự cố đánh đúng vào thứ đang gánh trạng thái. Ở đây đó là **tiến độ của một việc chạy một lần**. Không có gì ở tầng sổ cái sai, nhưng tầng điều phối đã đánh rơi nó.

## 5. Publisher: gửi lại tới khi có ACK

Trước C2, `ledger publish` gửi một vòng rồi thoát; broker chết giữa chừng thì pod thoát với lỗi, agent khởi động lại, và publisher gửi lại **từ đầu**. Kết quả vẫn đúng (ID cố định theo seed, idempotency chặn bản trùng), nhưng mỗi lần loopmq chết là thêm vài trăm bản trùng, và với 100 execution/s thì mỗi lần như vậy mất thêm 30 s.

[Publisher.java](../../ledger/src/main/java/dev/ledgerline/Publisher.java) làm như producer trong ledger 03:
- gửi **cùng** bản ghi trên kết nối mới cho tới khi broker ACK, rồi mới sang bản ghi sau; bản gửi lỗi mà broker đã ghi thành bản trùng nằm **sau** bản gốc, nên thứ tự lần đầu xuất hiện vẫn là thứ tự sinh;
- backoff 50 ms, gấp đôi tới 1 s, về lại 50 ms sau một lần thành công;
- bỏ cuộc (thoát lỗi) khi một bản ghi lỗi liên tục quá `--give-up-after` (mặc định 120 s): broker mất hẳn là việc của người vận hành;
- `--rate N`: bản ghi thứ i gửi lúc `t0 + i/N`. Sau một lần chờ broker, nó gửi bù cho kịp nhịp, không dời cả lịch về sau.

## 6. So sánh

| | ledger 03 (giai đoạn 5) | C2 trên loopkube |
|---|---|---|
| Ai chết | 3 tiến trình | container, tiến trình trong container, cgroup (OOM), agent, cả node, API server, DB của control plane |
| Ai khởi động lại | test, bằng tay | ReplicaSet, StatefulSet, Job, agent (backoff), node lifecycle |
| Lịch | seed, 0,2–1,2 s một lần, 20 s | seed, 1,5–4 s một lần, mỗi loại 3 lần |
| Kiểm cuối | đủ số, số dư bằng mô hình, bất biến | đủ số, không bị từ chối, bất biến, không bao giờ hai writer |
| Lỗi tìm ra | thứ tự commit offset (mutation) | pod trần bị dời mất khi node mất |

Kubernetes thật thường dùng Chaos Mesh hoặc Litmus: xóa pod, `kill` trong container, stress bộ nhớ, network partition, làm node `NotReady` bằng cách dừng kubelet. Các loại ở đây tương ứng với PodChaos (pod-kill, container-kill), StressChaos (hạ `memory.max` mạnh hơn: OOM ngay, không phải áp lực dần), và làm node mất bằng cách dừng kubelet. Không có network partition hay độ trễ mạng, vì cụm chỉ có một node.

## 7. Giới hạn

- **Một node.** Pod bị dời quay lại chính node đó khi nó Ready lại. Chưa thử được việc pod chạy sang node khác trong lúc node cũ còn container sống (B4b đã test phần này ở mức controller với hai agent).
- **Không chaos mạng** (độ trễ, mất gói, partition) và không chaos đĩa (đầy, I/O chậm, fsync lỗi). Mất điện thật đã được mô phỏng riêng cho cả ba store ở giai đoạn 5.
- **Kiểm cuối chưa so số dư với mô hình** như ledger 03. Ở đây có hai worker đọc song song, nên thứ tự áp dụng không cố định, và "từ chối vì thiếu tiền" phụ thuộc thứ tự. Thay vào đó, mỗi tài khoản được nạp dư rất nhiều, và kiểm `REJECTED=0`.
- **Scheduler và controller manager chưa bị giết.** Hai thứ này không giữ trạng thái riêng (B3, B4b), nhưng chưa có bằng chứng chạy thật.
- Seed cố định nạn nhân theo **số thứ tự**, không theo tên. Tên pod ngẫu nhiên, nên cùng seed có thể đánh vào một worker khác.
