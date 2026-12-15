# loopbox 04: Vòng đời container không cần daemon — create, start, kill, wait, delete

[Mục lục tài liệu](../README.md) · [loopbox 01](01-namespaces-pivot-root.md) · [loopbox 02](02-cgroups-v2.md) · [loopbox 03](03-privileges-seccomp.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [lifecycle.rs](../../loopbox/src/lifecycle.rs), [state.rs](../../loopbox/src/state.rs), phần `wait_for_start` và `spawn_init` trong [container.rs](../../loopbox/src/container.rs); test [lifecycle.rs](../../loopbox/tests/lifecycle.rs).

Ba bài trước chỉ có `loopbox run`: loopbox chạy ở foreground và chết cùng container. Node agent của loopkube (mốc B2) cần nhiều hơn thế:
- tạo container, để nó chạy tiếp sau khi lệnh gọi đã thoát;
- hỏi lại trạng thái bất cứ lúc nào;
- dừng và xóa container;
- và quan trọng nhất, **tự chết rồi lên lại vẫn biết container nào đang chạy**.

Bài này làm phần đó, theo đúng cách runc và podman làm: **không có daemon**.

## 1. Dùng thế nào

```bash
R="--root /run/loopbox"                         # mặc định, có thể bỏ
sudo loopbox $R create --name web --rootfs ./rootfs --memory 64m -- /bin/server
sudo loopbox $R ps                              # web  created
sudo loopbox $R start web                       # giờ /bin/server mới chạy
sudo loopbox $R logs web                        # stdout + stderr
sudo loopbox $R kill web TERM                   # hoặc INT, HUP, KILL...
sudo loopbox $R wait web; echo $?               # chờ dừng, trả mã thoát của nó
sudo loopbox $R delete web                      # --force để kill trước rồi xóa
```

| Lệnh | Làm gì |
|---|---|
| `create` | Dựng container trong nền: cgroup, namespace, mount, hạ quyền, tìm COMMAND trong PATH. COMMAND **chưa** chạy |
| `start NAME` | Cho COMMAND chạy |
| `kill NAME [SIGNAL]` | `TERM` (mặc định), `INT`, `HUP`, `QUIT`, `USR1`, `USR2`, `WINCH` tới COMMAND; `KILL` giết mọi tiến trình cùng lúc |
| `wait NAME` | Chặn tới khi container dừng, thoát với mã của nó |
| `logs NAME` | In stdout và stderr (gộp chung) |
| `state NAME` | In trạng thái dạng `key=value`, để chương trình khác đọc |
| `delete [--force] NAME` | Xóa container đã dừng; từ chối nếu còn mount bên dưới |
| `ps` | Liệt kê |

`create` nhận mọi tùy chọn của `run`, thêm `--log-max SIZE` (mặc định 1 MiB).

## 2. Không daemon thì trạng thái nằm ở đâu?

Docker có `dockerd` chạy suốt, giữ trạng thái trong bộ nhớ. Daemon chết thì mất khả năng quản lý container, và mọi lệnh đều phải đi qua nó (nên ai gọi được socket của nó coi như có root). runc và podman chọn cách khác: **mỗi lệnh là một tiến trình ngắn**, đọc và ghi một thư mục cho mỗi container.

```
/run/loopbox/                 0700, của root
  web/
    state         key=value, ghi đè nguyên khối (ghi file tạm rồi rename)
    lock          flock quanh mỗi lần đọc-sửa-ghi state
    monitor.lock  monitor flock suốt đời nó
    exec.fifo     COMMAND chặn ở đây tới khi start (start xong thì xóa)
    log, log.1    output của COMMAND, xoay vòng theo --log-max
```

**Vì sao `/run`:** đó là tmpfs. Sau khi khởi động lại máy, không container nào còn chạy, và cũng không còn file trạng thái nào nói ngược lại.

**Vì sao `key=value` chứ không JSON:** loopbox không có dependency, và mười một trường thì chỉ cần `split_once('=')`.
- Lệnh của người dùng có thể chứa xuống dòng, tức là có thể chèn thêm một dòng `status=running` giả. Vì vậy mọi ký tự điều khiển bị thay bằng `?`. Unit test `a_command_cannot_break_the_format` kiểm đúng trường hợp này.
- Ghi bằng file tạm rồi `rename`: người đọc thấy bản cũ hoặc bản mới, không bao giờ thấy nửa này nửa kia.

## 3. Tách `create` và `start` bằng một FIFO

Vì sao không gộp thành một lệnh? Vì người gọi muốn biết **dựng có thành công không**, tách biệt với "chương trình chạy được bao lâu". runc tách hai bước như sau, và loopbox làm theo:

```
loopbox create ──fork──▶ monitor ──fork──▶ init (PID 1) ──fork──▶ workload
     │                                                              │ dựng xong: mount, pivot_root,
     │                                                              │ hạ quyền, cwd, tìm COMMAND
     │◀──────────────── 0x06 ("sẵn sàng") qua pipe lỗi ─────────────┤
  thoát 0                                                           │ open("/proc/self/fd/N", O_WRONLY)
                                                                    │   ... chặn ở đây ...
loopbox start ── open(exec.fifo, O_RDONLY|O_NONBLOCK) ─────────────▶│ open xong, ghi "0"
     │◀──────────────────────── đọc được "0" ───────────────────────┤ cài seccomp, execve(COMMAND)
  thoát 0
```

**Các chi tiết đáng nói:**

- **Mọi thứ có thể hỏng đều chạy trước khi chặn.** Lệnh không có trong PATH thì chính `create` trả 127 và xóa sạch thư mục của nó. Test `mistakes_are_refused_and_leave_nothing_behind` kiểm điều này.
- **Làm sao workload thấy được một FIFO trên host, khi nó đã `pivot_root` vào rootfs khác?**
  - Monitor mở FIFO bằng `O_PATH` khi còn ở host. `O_PATH` chỉ "trỏ" tới file mà không mở để đọc ghi, nên không bị chặn như `open` một FIFO bình thường.
  - Descriptor đó đi qua `fork` và `pivot_root` nguyên vẹn.
  - Workload mở lại nó qua `/proc/self/fd/N`, lần này với quyền ghi thật.
- **FIFO có mode `0622`.** Nhờ vậy workload đã đổi sang `--user 1000` vẫn mở để ghi được. Người khác không với tới được vì thư mục chứa nó là `0700`. runc cũng dùng `0622`. Test chạy `--user 1000 id -u` đi qua đúng con đường này, và mutant đổi thành `0600` bị test đó bắt.
- **`create` biết workload đã sẵn sàng nhờ một byte `0x06`** gửi trên cùng pipe dùng để báo lỗi. Một thông báo lỗi không bao giờ bắt đầu bằng byte đó.
  - Sau khi `start`, không còn ai đọc pipe ấy nữa. Workload chép stderr đè lên descriptor của pipe (`dup3`), nên lỗi muộn (cài seccomp, `execve`) rơi vào log.

## 4. Monitor: ai là cha của init khi `create` đã thoát?

Phải có một tiến trình chờ init, vì chỉ cha mới lấy được mã thoát qua `waitpid`. Mỗi hệ thống đặt nó một chỗ:
- podman có `conmon`;
- containerd có `containerd-shim`;
- runc thì để init thành con của người gọi.

loopbox có **monitor**: chính bộ giám sát của `loopbox run`, chạy trong nền:

1. `setsid()`: một session mới, không còn terminal điều khiển. Ctrl-C hay đóng terminal đã gõ `create` không chạm tới container.
2. stdin là `/dev/null`; stdout và stderr là một pipe log, init và COMMAND thừa hưởng nó. Bước này làm **ngay đầu tiên**, để người gọi `create` (test, agent) không bao giờ phải chờ một pipe mà monitor còn giữ.
3. Tạo cgroup, fork init (như `run`), ghi `init_pid` và `cgroup_id` vào `state`.
4. Chờ init thoát, rồi ghi `status=stopped`, mã thoát, OOM và việc đã xóa cgroup hay chưa.

### Bài học: tiến trình bơm log phải là tiến trình, không thể là luồng

Bản đầu tiên bơm log bằng một luồng (`std::thread::spawn`) và monitor panic ngay. strace cho thấy:

```
rt_sigprocmask(SIG_BLOCK, ...)
clone3({flags=CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|CLONE_THREAD|...}) = -1 EINVAL
write(2, "thread 'main' panicked at .../thread/functions.rs:131...")
```

- **Nguyên nhân:** sau `unshare(CLONE_NEWPID)`, tiến trình gọi có "PID namespace cho con" khác namespace của chính nó. Kernel từ chối tạo **luồng** trong tình trạng đó, vì một luồng không thể thuộc PID namespace khác với tiến trình của nó. `clone` với `CLONE_THREAD` trả `EINVAL`.
- **Tạo luồng trước khi `unshare` cũng không được:** sau đó monitor còn `fork` init. Fork một tiến trình nhiều luồng thì luồng kia có thể đang giữ khóa của allocator đúng lúc fork, và init sẽ treo ở `malloc` đầu tiên.
- **Cách sửa:** bơm log bằng một **tiến trình** fork ra **trước** `unshare`. Nó nằm ngoài namespace và ngoài cgroup của container, đọc pipe tới EOF, tức là tới khi init và mọi tiến trình trong container đã thoát.

## 5. Còn sống hay đã chết: hỏi khóa, không hỏi pid

Câu hỏi khó nhất của một runtime không daemon là: "`state` ghi `running`, có đúng không?" Monitor có thể đã bị `kill -9`, máy có thể đã mất điện. Một pid ghi trong file cũng không đáng tin: tiến trình đó có thể đã chết, và số pid đã được cấp cho một tiến trình khác.

loopbox dùng **`flock`**:
- `create` khóa `monitor.lock` (độc quyền) **trước** khi fork, nên monitor sinh ra là đã giữ khóa.
- init, bộ bơm log và workload (trước `execve`) thừa hưởng descriptor đó. Khóa được giữ tới khi tiến trình cuối cùng của container biến mất.
- Kernel tự nhả `flock` khi descriptor cuối cùng đóng, **dù tiến trình chết kiểu gì, kể cả `SIGKILL`**.

Từ đó suy ra cách các lệnh hỏi:

| Lệnh | Hỏi thế nào |
|---|---|
| `ps`, `state`, `start`, `kill`, `delete` | Thử `flock(LOCK_SH \| LOCK_NB)`. Bị từ chối nghĩa là monitor còn sống |
| `wait` | `flock(LOCK_SH)` có chặn: tự động trả về đúng lúc container chết, không cần vòng lặp |

Kết hợp với file (hàm `effective` trong `state.rs`):

| File ghi | Khóa | Kết luận |
|---|---|---|
| `stopped` | bất kỳ | dừng, có mã thoát |
| `created` hoặc `running` | đang bị giữ | đúng như file |
| `created` hoặc `running` | không ai giữ | **dừng, mất monitor** (`monitor_lost=true`): không biết mã thoát, và nói thẳng ra là không biết |

Test `a_killed_monitor_is_reported_and_cleaned_up`:
- `kill -9` monitor;
- init chết theo nhờ `PR_SET_PDEATHSIG` ([bài 01](01-namespaces-pivot-root.md));
- `ps` báo `stopped` với exit `unknown`;
- `wait` trả lỗi "died without recording";
- cgroup bị bỏ lại (rỗng), và `delete` dọn nó.

## 6. `kill`: không bao giờ bắn nhầm tiến trình

| Signal | Đi đâu | Vì sao |
|---|---|---|
| `KILL` | Ghi `1` vào `cgroup.kill` | Kernel giết **mọi** tiến trình trong cgroup trong một bước, kể cả tiến trình vừa fork trong lúc đang giết. Không cần pid nào |
| `TERM`, `INT`, `HUP`, `QUIT`, `USR1`, `USR2`, `WINCH` | Tới init qua **pidfd**, init chuyển tiếp cho COMMAND | Đây chính là tập signal init chuyển tiếp |
| Các signal khác | Bị từ chối | Kernel **bỏ** signal có hành động mặc định gửi tới PID 1 của một namespace (trừ `KILL`/`STOP` từ namespace cha). Gửi `SEGV` tới init là im lặng không có gì xảy ra, nên từ chối luôn cho rõ ràng |

**pidfd chống pid bị tái dùng như sau:**

```
pidfd = pidfd_open(init_pid)                        # 1. "nắm" lấy một TIẾN TRÌNH cụ thể
đọc /proc/<init_pid>/cgroup == "0::/loopbox/<name>"  # 2. kiểm tra nó đúng là init của container
pidfd_send_signal(pidfd, sig)                       # 3. gửi qua cái đã nắm
```

- Nếu pid đã bị cấp cho tiến trình khác **trước** bước 1, bước 2 thấy cgroup sai và từ chối.
- Nếu bị cấp lại **sau** bước 1, pidfd vẫn trỏ vào tiến trình cũ, đã chết, nên bước 3 trả `ESRCH` thay vì bắn vào người mới đến.
- `kill(pid, sig)` thường thì không phân biệt được hai trường hợp này.

Test `stale_pids_and_reused_names_are_never_hit`:
- tự dựng một container "giả" có `init_pid` là một tiến trình `sleep` bất kỳ trên host;
- một tiến trình khác giữ `monitor.lock` để container trông như còn sống;
- `kill TERM` và `kill KILL` đều bị từ chối, và `sleep` vẫn sống.

## 7. Log có trần

Một container in vô hạn không được phép làm đầy đĩa host, hay đầy `/run`, vốn là RAM. Bộ bơm ghi vào `log`:
- trước khi file vượt quá `--log-max`, nó ghi đúng phần còn chỗ;
- đổi tên file thành `log.1` (đè lên bản cũ);
- mở `log` mới.

Vậy trên đĩa không bao giờ quá 2 × `--log-max`, giống `max-size` + `max-file=2` của driver `json-file` trong Docker.

Test `the_log_is_capped_and_keeps_the_latest_output`:
- `seq 1 20000` in ra 108.894 byte, với `--log-max 8k`;
- `log.1` đúng 8.192 byte, `log` ≤ 8.192 byte;
- `log.1` nối với `log` **chính là đuôi** của output thật: không mất, không lặp, không lẫn thứ tự.

## 8. Xóa an toàn

Đây là chỗ các container runtime thật đã gây mất dữ liệu: xóa đệ quy thư mục của container trong khi bên dưới vẫn còn một **bind mount** từ host. `rm -rf` đi xuyên qua mount và xóa luôn dữ liệu trên host. `delete` có ba lớp chặn:

1. **Không có mount nào bên dưới.**
   - Đọc `/proc/self/mountinfo` (trường thứ năm, giải mã escape `\040`).
   - Nếu có mount nằm trong thư mục thì từ chối, và từ chối **trước khi kill gì cả**: một lệnh `delete --force` bị từ chối không thay đổi gì.
2. **Không đi theo symlink.** Dùng `symlink_metadata`, gặp symlink thì `unlink` chính nó.
3. **Không đổi filesystem.** Gặp thư mục có số thiết bị khác thì dừng. Lớp này phòng trường hợp ai đó mount thêm sau khi lớp 1 đã kiểm.

Ngoài ra, tên container đã qua `check_name` (một thành phần đường dẫn, không `/`, không `..`), và state root phải thuộc root, không ai khác ghi được.

**cgroup bị sót cũng cần cẩn thận:**
- Monitor chết thì cgroup `/sys/fs/cgroup/loopbox/web` ở lại. Nhưng nếu trong lúc đó có một container **khác** cũng tên `web` (từ state root khác, hay một `loopbox run --name web`) thì sao?
- `state` lưu **inode** của thư mục cgroup lúc tạo (đó cũng là cgroup id của kernel). `delete` chỉ đụng tới cgroup tên `web` nếu inode vẫn khớp.
- Test dựng một cgroup cùng tên nhưng khác id, và kiểm rằng `delete` để yên nó.

Test `delete_never_reaches_through_mounts_or_symlinks`:
- trong thư mục container đặt một symlink **và** một bind mount, cả hai trỏ tới một thư mục host có file `canary`;
- `delete --force` bị từ chối, container vẫn `created`, `canary` còn nguyên;
- gỡ mount rồi xóa lại thì thành công, `canary` vẫn còn nguyên.

## 9. Bằng chứng

**7 test tích hợp** chạy bằng root ([tests/lifecycle.rs](../../loopbox/tests/lifecycle.rs)), cộng 8 unit test mới (định dạng `state`, phán đoán sống/chết, parse lệnh, giải mã mountinfo, và một test tất định cho bơm log: đẩy 12.345 byte qua pipe với trần 5000 thì `log.1` đúng 5000 byte, `log` còn 2345 byte, ghép lại đúng bằng phần đuôi dữ liệu). Toàn bộ loopbox giờ có 61 test. Bước cuối của CI kiểm thêm rằng không còn state root, bind mount hay tiến trình `sleep 1000` nào sót lại.

| Test | Chứng minh |
|---|---|
| `create_sets_up_and_start_runs` | Sau `create`: cgroup đã có, COMMAND **chưa** chạy (file đánh dấu chưa có). `start` → `wait` trả 7, log có cả stdout lẫn stderr, cgroup biến mất. `--user 1000` qua được FIFO. Một container `sleep 1; exit 4` buộc `wait` phải thật sự chờ: trả 4 sau ít nhất 700 ms |
| `kill_forwards_signals_and_kill_9_takes_everything` | `TERM` tới trap → mã 3. COMMAND bỏ qua `TERM` và có con chạy nền → `KILL` hạ hết → 137. Container chưa `start` cũng dừng được (143) |
| `a_killed_monitor_is_reported_and_cleaned_up` | Mục 5 |
| `delete_never_reaches_through_mounts_or_symlinks` | Mục 8 |
| `the_log_is_capped_and_keeps_the_latest_output` | Mục 7 |
| `mistakes_are_refused_and_leave_nothing_behind` | Lệnh không tồn tại → `create` trả 127, không sót thư mục hay cgroup; trùng tên bị từ chối mà không phá container đầu; container đang chạy không bị xóa nếu thiếu `--force` |
| `stale_pids_and_reused_names_are_never_hit` | Mục 6 và 8 |

**Mutation testing:** chạy lại toàn bộ 49 mutant của A1–A3 cùng 18 mutant mới cho A6 (mỗi mutant sửa đúng một dòng, build lại, chạy cả 61 test). Kết quả **67/67 bị bắt**. Đường đi tới con số này cần kể đủ:

- **Lần chạy đầu được 65/67.** Hai mutant sống sót, và cả hai là lỗ hổng của test chứ không phải của code:
  - *"`wait` không chờ"*: mọi container trong test đều đã dừng trước khi gọi `wait`, nên một `wait` trả ngay vẫn đọc đúng mã thoát. Vá bằng container `sh -c 'sleep 1; exit 4'`: `wait` phải trả 4 **và** mất ít nhất 700 ms.
  - *"log không bao giờ bị cắt"*: trần 8 KiB chia hết cho khối đọc 4096 byte, nên phép so sánh sai `>` với `>=` cho cùng kết quả. Đổi trần trong test sang 5000 và thêm unit test tất định cho `pump_log` (nêu ở trên).
- **Một lần "sống sót" là do binary cũ, không phải do test.** Trong lúc kiểm lại, mutant *"log không bao giờ bị cắt"* có lần qua đủ 61 test, kể cả unit test tất định, điều không thể xảy ra nếu binary đã thật sự chứa mutant. Chạy 40 lần riêng lifecycle và 12 lần cả bộ đều không có lỗi nào. Kết luận: runner đã chạy binary chưa được build lại, vì cargo quyết định build lại dựa vào mtime.
  - Cách vá đầu tiên là xóa `target/debug/.fingerprint/loopbox-*` trước mỗi mutant, và commit đầu của bài này đã ghi như vậy. **Cách vá đó không có tác dụng.** Cargo 1.100 đã chuyển fingerprint sang `target/debug/build/<gói>/<hash>/fingerprint/`, nên runner xóa một thư mục không tồn tại.
  - Lỗi chỉ lộ ra ở lần chạy mutant của bài 05: năm mutant liên tiếp, trong đó hai cái không hề sửa `tar.rs`, đều "bị bắt" bởi cùng một unit test của tar. Về logic điều đó là không thể.
  - Cách vá hiện tại: runner **xóa toàn bộ thư mục target** trước mỗi mutant. loopbox không có dependency nên một lần build sạch chỉ tốn vài giây. Ngoài ra, lần nào log không có dòng `Compiling loopbox` thì kết quả bị đánh dấu là vô hiệu.
  - Toàn bộ 67 mutant của bài này và các bài trước được chạy lại với build sạch: **vẫn 67/67 bị bắt**. Kết quả cũ đúng, nhưng lúc đó chưa đủ căn cứ để tin.
- **Cột "bị bắt bởi"** ghi tên test thất bại. Vài mutant (`mounts not checked`, `delete checks mounts after killing`) bị bắt dưới nhãn "other": cả một binary test bị dừng giữa chừng nên không có tên test để ghi. Mutant vẫn bị phát hiện vì số test qua tụt từ 61 xuống 46.
- **Chưa có mutant** cho `setsid` của monitor và cho việc ghi `state` nguyên tử (`state.tmp` rồi rename). Hai chỗ này cần mô phỏng mất terminal và cắt điện giữa lúc ghi, nằm ngoài khả năng của bộ test hiện tại.

## 10. So với runc, podman và Docker

| | loopbox A6 | runc | podman | Docker |
|---|---|---|---|---|
| Daemon | Không | Không | Không | `dockerd` + `containerd` |
| Ai chờ init | monitor (một tiến trình mỗi container) | người gọi `runc` | `conmon` | `containerd-shim` |
| create/start | FIFO `exec.fifo`, mở lại qua `O_PATH` | Đúng cách này (`exec.fifo`) | qua runc | qua runc |
| Biết còn sống | `flock` của monitor | pid + thời điểm khởi động trong `/proc/<pid>/stat` | `conmon` + pid | daemon giữ trong bộ nhớ |
| Gửi signal | pidfd + kiểm cgroup; `KILL` qua `cgroup.kill` | pid, sau khi kiểm thời điểm khởi động của tiến trình | qua runc | qua runc |
| Log | Bộ bơm riêng, xoay vòng 2 file | Không lo (người gọi lo) | `conmon` ghi file k8s-file hoặc journald | Driver `json-file` có `max-size` |
| Xóa | Từ chối khi còn mount bên dưới, không đi theo symlink, không đổi filesystem | Tương tự (đã từng có lỗi) | qua runc | qua runc |

## 11. Giới hạn

1. **Chưa có `logs --follow`** và chưa tách stdout với stderr: hai luồng gộp chung một pipe, nên thứ tự giữa chúng là thứ tự ghi thật, nhưng không biết dòng nào thuộc luồng nào.
2. **Chưa có `exec`** (chạy thêm lệnh trong container đang chạy, cần `setns`). Node agent ở B2 sẽ cần nó cho probe dạng exec.
3. Container bị mất monitor thì **mã thoát không lấy lại được**. Đây là cái giá của việc không có daemon; runc cũng vậy.
4. Lớp 3 của xóa an toàn (so số thiết bị) **không bắt được** một bind mount từ cùng filesystem được thêm vào **giữa** lúc kiểm mountinfo và lúc xóa. Muốn kín hoàn toàn thì phải đi cây thư mục bằng `openat`/`unlinkat` với `O_NOFOLLOW` và kiểm `mnt_id` của từng thư mục (`statx`). Vì state root chỉ root ghi được, kẻ tấn công cần sẵn quyền root mới tạo được cuộc đua đó.
5. Không có mutant nào cho `setsid` và cho việc ghi `state` nguyên khối: chưa có test nào phân biệt được. Ghi lại để không ai tưởng là đã được kiểm.
