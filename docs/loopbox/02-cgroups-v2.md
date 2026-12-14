# loopbox 02: Giới hạn tài nguyên bằng cgroup v2 — memory, CPU, số tiến trình

[Mục lục tài liệu](../README.md) · [loopbox 01: namespace và pivot_root](01-namespaces-pivot-root.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [cgroup.rs](../../loopbox/src/cgroup.rs), [container.rs](../../loopbox/src/container.rs); test [cgroups.rs](../../loopbox/tests/cgroups.rs).

Namespace (bài 01) quyết định container **nhìn thấy** gì. cgroup quyết định container **được dùng** bao nhiêu. Thiếu cgroup thì một fork bomb hay một vòng lặp cấp phát bộ nhớ trong container vẫn hạ được cả máy.

## 1. Dùng thế nào

```bash
sudo loopbox run --rootfs ./rootfs --name ledger-db-0 \
    --memory 256m --cpus 0.5 --pids 64 -- /bin/loopdb-server ...
```

| Tùy chọn | File cgroup | Giá trị ví dụ |
|---|---|---|
| `--memory 256m` | `memory.max`, `memory.swap.max`, `memory.oom.group` | `268435456`, `0`, `1` |
| `--cpus 0.5` | `cpu.max` | `50000 100000` |
| `--pids 64` | `pids.max` | `64` |
| `--name ledger-db-0` | thư mục `/sys/fs/cgroup/loopbox/ledger-db-0` | mặc định `box-<pid>` |

## 2. cgroup v2 là một hệ thống file

Không có syscall riêng nào cho cgroup.
- Mỗi cgroup là một **thư mục** trong hệ thống file `cgroup2`, mount ở `/sys/fs/cgroup`.
- Giới hạn là các **file** trong thư mục đó.
- Đưa một tiến trình vào cgroup bằng cách **ghi pid của nó** vào `cgroup.procs`.
- `mkdir` tạo cgroup, `rmdir` xóa cgroup.

Cả [cgroup.rs](../../loopbox/src/cgroup.rs) chỉ dùng `std::fs`.

**Bố cục của loopbox:**

```text
/sys/fs/cgroup/                    root: bật cpu, memory, pids cho các con
└── loopbox/                       không chứa tiến trình nào; bật tiếp cho các con
    ├── ledger-db-0/               lá: init, workload và mọi tiến trình của container
    └── box-4242/
```

**Hai luật của kernel quyết định bố cục này:**
1. **Controller phải được cha cho phép.** Một controller chỉ dùng được ở cgroup con nếu cha có nó trong `cgroup.subtree_control`. Vì vậy loopbox ghi `+cpu`, `+memory`, `+pids` vào root rồi vào `loopbox/`.
   - Ghi từng controller một: controller `cpu` có thể từ chối (ví dụ khi có luồng realtime).
   - Lỗi chỉ dừng container nếu có giới hạn cần đến controller đó.
2. **Không có tiến trình ở nút trong** ("no internal processes"). Một cgroup không phải root đã chia controller cho con thì không được chứa tiến trình. Vì vậy `loopbox/` luôn rỗng, và tiến trình chỉ nằm ở lá.

**Về systemd:**
- Trên máy dùng systemd, systemd coi cây cgroup là của mình.
- loopbox tạo thư mục `loopbox/` ngay dưới root. Đây là cách driver `cgroupfs` của Docker làm, không đi qua cơ chế ủy quyền (delegation) của systemd như driver `systemd`.
- Cách này chạy được, nhưng systemd không biết gì về cây đó. Ghi lại đây như một giới hạn.

## 3. Vào cgroup trước khi có bất kỳ tiến trình nào

Thứ tự trong init (PID 1 của container):

```text
prctl(PDEATHSIG) → ghi "0" vào cgroup.procs → unshare(mount, UTS, IPC, net, cgroup) → mount… → fork workload
```

- **Ghi `"0"` nghĩa là "chính tiến trình đang ghi".** Init tự vào cgroup trước khi `fork` bất cứ thứ gì, nên mọi tiến trình của container sinh ra đã nằm sẵn trong giới hạn. Không có khe nào để một tiến trình chạy ngoài giới hạn.
- **Cách khác sẽ có khe hở:** tiến trình giám sát ghi pid của init *sau khi* `fork`. Nếu init chạy nhanh hơn và `fork` workload trước khi pid được ghi, workload nằm ngoài cgroup. runc tránh điều này bằng một pipe đồng bộ; kernel mới còn có `clone3(CLONE_INTO_CGROUP)`.
- **Tiến trình giám sát đứng ngoài cgroup.** Nó phải sống sót khi container bị OOM-kill, để báo lỗi và dọn dẹp. Test kiểm điều này.
- **cgroup namespace:** sau khi vào cgroup, init tạo cgroup namespace riêng. Bên trong container, `/proc/self/cgroup` đọc ra `0::/`: container thấy chính nó là gốc, và không biết cây cgroup của host.

## 4. Bộ nhớ

| File | Giá trị | Vì sao |
|---|---|---|
| `memory.max` | số byte | Giới hạn cứng: vượt mà không thu hồi được thì OOM killer chạy |
| `memory.swap.max` | `0` | **Không có dòng này, giới hạn gần như vô nghĩa.** Máy dev (WSL) có 2 GB swap: container vượt `memory.max` sẽ đẩy trang ra swap rồi chạy chậm dần, thay vì bị dừng. Test chứng minh trên đúng máy đó |
| `memory.oom.group` | `1` | Khi OOM, kill **cả container**, không chỉ tiến trình lớn nhất. Container còn init sống mà worker đã chết là trạng thái tệ hơn một lần khởi động lại sạch sẽ. Kubernetes từ 1.28 cũng bật `memory.oom.group` cho container trên cgroup v2; Docker mặc định không bật |

**Phát hiện OOM:**
- Mã thoát 137 chỉ nói "chết vì SIGKILL"; nó có thể đến từ OOM killer, từ `kill -9`, hay từ PDEATHSIG.
- loopbox đọc `memory.events` (dòng `oom_kill N`) của cgroup sau khi container dừng. Nếu `N > 0`, nó in `container … was killed: out of memory`.
- Docker lấy trường `OOMKilled` từ đúng nguồn này.
- Test kiểm cả hai chiều:
  - vượt giới hạn → 137 kèm thông báo;
  - `kill -9` khi không có giới hạn → 137 nhưng **không** có thông báo.

## 5. CPU

`cpu.max` có dạng `QUOTA PERIOD`, đơn vị micro giây: trong mỗi chu kỳ `PERIOD`, cgroup được chạy tối đa `QUOTA`.
- `--cpus 0.5` thành `50000 100000`: nửa nhân.
- `--cpus 2` thành `200000 100000`: hai nhân.
- Hết quota thì mọi luồng của cgroup phải chờ tới chu kỳ sau (bị *throttle*).

`--cpus` được đọc thành **phần nghìn nhân**, bằng số nguyên chứ không dùng số thực, nên `0.1` đúng bằng 100. Nhỏ nhất là `0.01`, tương ứng quota 1 ms, là mức nhỏ nhất kernel nhận.

**Đo thật trên WSL, 16 nhân (2026-12-15):**
- Một vòng lặp bận (`while :; do :; done`) với `--cpus 0.5` dùng **0,500 nhân**: lấy `usage_usec` trong `cpu.stat`, chia cho thời gian thực, đo trong 2 giây.
- Bị throttle 22–23 lần, tức gần như mọi chu kỳ 100 ms.
- Không có giới hạn thì vòng lặp đó dùng trọn 1 nhân.

**Cái giá của quota:** throttle tính theo chu kỳ. Một tiến trình nhiều luồng có thể tiêu hết quota trong vài ms đầu chu kỳ, rồi đứng yên tới hết 100 ms. Với dịch vụ nhạy độ trễ, điều này làm độ trễ đuôi tăng vọt. Kubernetes gặp đúng vấn đề này với CPU limit, và nhiều nơi chọn không đặt CPU limit cho dịch vụ như vậy. Ghi lại để đo khi chạy loopdb trên loopkube.

## 6. Số tiến trình

`pids.max` giới hạn số **task** trong cgroup, tính cả tiến trình lẫn luồng, gồm cả init. Hết chỗ thì `fork` và `clone` trả `EAGAIN`.

Test cho một shell thử tạo 100 tiến trình nền với `--pids 16`. Kết quả: 14–16 task (init, shell, và các `sleep` vừa chỗ). Không có giới hạn thì cả 100 đều chạy.

**Hai chi tiết khi viết test:**
- `ash` của busybox **hủy cả script** khi một lần `fork` thất bại. Vì vậy cơn fork chạy trong một `sh` con, còn `sh` cha đứng ngoài để đếm.
- Việc đếm chỉ dùng lệnh dựng sẵn của shell (`for d in /proc/[0-9]*`). Ở đúng giới hạn, ngay cả `ls` cũng không khởi động được.

Mọi test có thể làm hại máy khi giới hạn bị thiếu đều **tự chặn trần**:
- 100 lần fork, không phải fork bomb vô hạn;
- chuỗi nhân đôi 27 lần, dừng ở 128 MiB.

Nhờ vậy một mutant bỏ giới hạn chỉ làm test đỏ, không làm treo máy.

## 7. Dọn dẹp

Khi container dừng, tiến trình giám sát:
1. đọc `memory.events` để biết có OOM không;
2. nếu cgroup còn tiến trình (`cgroup.events`: `populated 1`), ghi `1` vào `cgroup.kill` (Linux ≥ 5.14) để SIGKILL cả nhóm cùng lúc. Kernel cũ thì kill từng pid trong `cgroup.procs`;
3. chờ tới khi `populated 0` (tối đa 5 giây);
4. `rmdir` thư mục.

**Chỉ `rmdir`, không bao giờ xóa đệ quy.** Thư mục cgroup chỉ chứa file ảo của kernel. `rmdir` tự từ chối (EBUSY) nếu cgroup còn tiến trình, nên không thể vô tình phá một container đang chạy.

**Khoảng trống đã biết:** nếu chính loopbox bị SIGKILL, container vẫn chết theo (PDEATHSIG), nhưng thư mục cgroup rỗng còn lại vì không ai `rmdir` nó.
- Test `killing_loopbox_kills_the_container` ghi nhận đúng điều này: nó kiểm thư mục còn đó, rồi tự `rmdir`.
- Mốc A6 (state dir) sẽ dọn những cgroup mồ côi như vậy.

## 8. Lỗi tìm ra nhờ A2 (có từ A1)

Bản A1 cho tiến trình giám sát `unshare` mọi namespace rồi mới `fork`. Vì vậy init ở **cùng** mount namespace với nó, và `pivot_root` của init đổi root của cả tiến trình giám sát.

A1 không lộ lỗi vì tiến trình giám sát không đọc file nào sau đó. Ở A2, nó cần `rmdir` cgroup ở `/sys/fs/cgroup` của host và nhận ENOENT: đường dẫn đó không còn tồn tại trong root mới.

Sửa: tiến trình giám sát chỉ tạo PID namespace (vốn chỉ áp dụng cho con), còn init tự tạo phần còn lại. Có test hồi quy riêng và một mutant tái hiện đúng lỗi này. Chi tiết ở [bài 01, mục 3](01-namespaces-pivot-root.md#3-ba-tiến-trình).

## 9. Bằng chứng

**5 test cgroup** chạy binary thật bằng root (WSL Ubuntu 24.04 trên máy dev, và máy ảo `ubuntu-24.04` trong CI):

| Test | Chứng minh |
|---|---|
| `memory_limit_kills_the_whole_container` | Chuỗi tăng tới 128 MiB với `--memory 32m` → mã 137 kèm `out of memory`, không chạy được tới dòng cuối dù máy có 2 GB swap. Cùng script đó với `--memory 1g` chạy hết. `kill -9` thường → 137 nhưng **không** báo OOM |
| `pids_limit_stops_a_fork_storm` | 100 lần fork với `--pids 16` → 14–16 task; không có giới hạn → hơn 100 |
| `cpu_limit_is_enforced` | Vòng lặp bận với `--cpus 0.5` dùng 0,35–0,56 nhân (đo được 0,500) và có bị throttle |
| `cgroup_lives_exactly_as_long_as_the_container` | Lúc chạy: init và workload nằm ở `/loopbox/<name>`, các file giới hạn đúng giá trị, tiến trình giám sát ở ngoài, bên trong thấy `0::/`. Trùng tên → 125, container đầu không sao. Khi dừng: thư mục cgroup biến mất |
| `no_limits_means_unlimited_but_still_a_cgroup` | Không có tùy chọn → vẫn có cgroup (để dọn dẹp), mọi giới hạn là `max` |

Thêm 5 unit test: đọc `64m`, `0.5`, kiểm tên; `cpu.max` đúng thang đo.

**Mutation testing: bắt được 30/30**, gồm 19 mutant của A1 (đã cập nhật theo code mới) và 11 mutant của A2:
- init không vào cgroup;
- bỏ lần lượt `memory.max`, `memory.swap.max=0`, `memory.oom.group`, `cpu.max`, `pids.max`;
- quota CPU sai 10 lần;
- OOM không bao giờ được báo, hoặc luôn bị báo;
- cgroup không được xóa;
- trùng tên thì vào chung cgroup;
- tiến trình giám sát tự `unshare` mount namespace (tái hiện lỗi ở mục 8).

**Nói thẳng hai điểm về kết quả này:**
- Mutant "bỏ `memory.oom.group`" chỉ bị bắt vì test đọc lại giá trị file. Chưa có test **hành vi** nào cho thấy thiếu nó thì có gì khác.
  - Lý do: trong các script hiện tại, tiến trình chiếm bộ nhớ chính là workload, nên kill riêng nó cũng làm container dừng.
  - Muốn có test hành vi thì cần một container có tiến trình phụ (ví dụ sidecar) sống sót sau khi worker bị OOM-kill. Đó sẽ là việc của C1.
- Khi một file test đỏ, cargo dừng, không chạy các file test sau. Vì vậy cột "bị test nào bắt" trong log mutation có thể thiếu tên test. Con số "bị bắt" thì không bị ảnh hưởng.

## 10. So với Docker và Kubernetes

| | loopbox A2 | Docker / runc | Kubernetes (kubelet) |
|---|---|---|---|
| Nơi đặt cgroup | `/sys/fs/cgroup/loopbox/<name>` | `cgroupfs`: `/docker/<id>`; hoặc driver `systemd`: `system.slice/docker-<id>.scope` | `kubepods.slice/…/pod<uid>/<container>`, có thêm tầng QoS |
| Vào cgroup | init tự ghi `0` trước khi `fork` | runc ghi pid trong lúc init chờ trên pipe đồng bộ | qua runc |
| Swap | luôn `0` khi có `--memory` | `--memory-swap` mặc định bằng 2 lần `--memory` | tắt swap là mặc định lâu năm; có hỗ trợ swap từ 1.28 |
| OOM cả nhóm | luôn bật | không | bật trên cgroup v2 từ 1.28 |
| Báo OOM | `memory.events` | `memory.events` → `OOMKilled` | `OOMKilled` trong status |
| CPU | `cpu.max` (quota) | `--cpus` → `cpu.max` | `limits.cpu` → `cpu.max`; `requests.cpu` → `cpu.weight` |
| Dọn dẹp khi runtime chết | chưa (A6) | containerd-shim giữ container | kubelet dọn theo pod |

loopbox chưa có `cpu.weight` (chia CPU theo tỷ lệ khi tranh chấp, tương ứng `requests.cpu` của Kubernetes). Việc đó sẽ thêm khi scheduler của loopkube cần đến.

## 11. Giới hạn

- Chưa giới hạn I/O đĩa (`io.max`) và chưa có `cpuset`.
- Chưa có `cpu.weight` hay `memory.high` (giới hạn mềm, bắt thu hồi trước khi OOM).
- Thư mục cgroup rỗng bị sót lại khi loopbox bị SIGKILL (mục 7).
- Không đi qua systemd (mục 2).
