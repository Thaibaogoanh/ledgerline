# loopbox 07: `exec` — chạy thêm một lệnh trong container đang chạy

[Mục lục tài liệu](../README.md) · [loopbox 03](03-privileges-seccomp.md) · [loopbox 04](04-lifecycle.md) · [loopkube 02](../loopkube/02-node-agent.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- `exec` trong [lifecycle.rs](../../loopbox/src/lifecycle.rs);
- `exec_child` và `exec_conf` trong [container.rs](../../loopbox/src/container.rs);
- [execconf.rs](../../loopbox/src/execconf.rs);
- `join_namespaces` trong [sys.rs](../../loopbox/src/sys.rs).

Test: [tests/exec.rs](../../loopbox/tests/exec.rs).

Exec probe của node agent ([loopkube 02](../loopkube/02-node-agent.md)) cần chạy một lệnh như `pg_isready` **bên trong** container đang chạy. Trước bài này loopbox chưa làm được việc đó, nên exec probe trên loopbox thật luôn báo hỏng. Đây chính là `docker exec`, `runc exec` và `kubectl exec`.

Yêu cầu khó nhất không phải là "vào được container". Yêu cầu khó nhất là: **lệnh chạy bằng `exec` không được có nhiều quyền hơn COMMAND**. Exec chạy dưới root trên host. Nếu nó quên hạ một capability hay quên seccomp, mọi probe đều thành một lỗ.

## 1. Dùng thế nào

```bash
sudo loopbox exec web -- pg_isready -h 127.0.0.1    # mã thoát của lệnh là mã thoát của exec
sudo loopbox exec web cat /etc/hostname             # "--" không bắt buộc
sudo loopbox exec web sh -c 'exit 7'; echo $?       # 7
sudo loopbox exec web khong-co; echo $?             # 127, giống shell
```

Các tùy chọn đứng sau NAME là của COMMAND (`exec web --user x` chạy chương trình `--user`), nên không có cách nào xin thêm quyền qua dòng lệnh.

Mã thoát:
- 0–255: mã của lệnh;
- 128 + n: lệnh chết vì signal n (`kill -9` → 137);
- 125: loopbox không dựng được môi trường;
- 126: có file nhưng không chạy được;
- 127: không tìm thấy lệnh.

Exec bị từ chối, với thông báo rõ ràng, khi container chỉ mới `created`, đã `stopped`, không tồn tại, hoặc `exec.conf` bị hỏng.

## 2. Các bước, theo đúng thứ tự

```
loopbox exec web -- cmd
 │ 1. đọc state: status phải là running, có init_pid và cgroup_id
 │ 2. đọc exec.conf (do create ghi, xem mục 4)
 │ 3. pidfd = pidfd_open(init_pid)
 │ 4. /proc/<init_pid>/cgroup == "0::/loopbox/web" ?        ← đúng tiến trình chưa
 │ 5. pidfd_send_signal(pidfd, 0)                          ← vẫn còn sống
 │ 6. chặn các signal sẽ chuyển tiếp
 │ 7. ghi pid của mình vào cgroup.procs của container
 │ 8. setns(pidfd, NEWNS|NEWPID|NEWUTS|NEWIPC|NEWCGROUP|NEWNET)
 │ 9. fork
 ├── con:  PDEATHSIG=SIGKILL → reset signal → hạ quyền (uid, gid, capability, no_new_privs)
 │         → chdir cwd → tìm cmd trong PATH của container → seccomp → execve
 └── cha:  tự hạ xuống chỉ còn CAP_KILL + no_new_privs → chờ con, chuyển tiếp signal,
           trả mã thoát của con
```

### Bước 3–5: tránh pid bị dùng lại

State chỉ lưu một con số `init_pid`. Nếu container vừa chết và kernel cấp lại số đó cho một tiến trình khác của host, `nsenter -t <pid>` sẽ vào namespace của tiến trình lạ kia, có thể là namespace của chính host.

loopbox làm theo ba bước:
1. Mở `pidfd`. Từ lúc này pidfd chỉ tới **một** tiến trình cố định, không bị nhầm sang tiến trình khác dù số pid có được dùng lại.
2. Đọc `/proc/<pid>/cgroup`. Tiến trình phải nằm đúng trong `/loopbox/<name>`.
3. `pidfd_send_signal(pidfd, 0)` thành công nghĩa là tiến trình của pidfd chưa thoát. Một pid chỉ được cấp lại sau khi tiến trình cũ đã thoát, nên lần đọc `/proc` ở bước 2 nói về đúng tiến trình đó.

Sau đó `setns` nhận **chính pidfd**, không mở `/proc/<pid>/ns/*`. Từ Linux 5.8, `setns(pidfd, flags)` vào nhiều namespace trong một lời gọi, và không để lại khe hở nào giữa lúc kiểm và lúc dùng.

### Bước 7: vào cgroup trước namespace

Tiến trình vào cgroup trước khi fork, nên con sinh ra đã nằm sẵn trong cgroup của container, không có lúc nào nằm ngoài. Nhờ vậy:
- memory, CPU và `pids.max` của container tính cả lệnh exec. Probe chạy hoang không ăn được RAM của host;
- `delete --force` (ghi `cgroup.kill`) giết luôn lệnh exec đang chạy. Có test cho việc này;
- `CLONE_NEWCGROUP` được join **sau**, nên trong container lệnh thấy cgroup của mình là `0::/`, giống COMMAND.

### Bước 8–9: vì sao phải fork

`setns(CLONE_NEWPID)` không đổi PID namespace của chính tiến trình gọi. Nó chỉ quyết định namespace của **con** sinh ra sau đó. Vì vậy cần fork:
- con là tiến trình đầu tiên thật sự ở trong container (thấy init là pid 1, chỉ thấy tiến trình của container);
- cha vẫn ở ngoài để chờ con và trả mã thoát.

Cha là chỗ nguy hiểm: nó chạy dưới root, đã ở trong mount namespace của container, và sống bằng thời gian chạy của lệnh. Vì thế ngay sau fork, cha tự hạ xuống `CAP_KILL` (đủ để chuyển signal cho con), bật `no_new_privs` và bỏ mọi capability khác khỏi bounding set. Đây đúng là hàm `confine_init` mà init của container dùng ([loopbox 04](04-lifecycle.md)). Test đọc `/proc/<cha>/status` và đòi `CapEff`, `CapPrm`, `CapBnd` đều bằng `0000000000000020`, còn `NoNewPrivs` bằng 1.

Con đặt `PR_SET_PDEATHSIG = SIGKILL` ngay đầu. Probe hết giờ thì agent giết `loopbox exec`, và lệnh bên trong chết theo, không thành mồ côi trong container. Test làm đúng việc đó bằng `kill -9` vào cha.

Mạng không cần trường hợp riêng. Container `--net host` dùng chung network namespace với host, và `setns` vào namespace mình đang ở sẵn chỉ là một thao tác không làm gì. Bản đầu có đoạn code so inode của `/proc/<init>/ns/net` với `/proc/self/ns/net` để bỏ `CLONE_NEWNET` trong trường hợp này. Mutation testing cho thấy đoạn đó thừa: mutant "luôn join" vẫn qua mọi test, kể cả test `--net host`. Nên đoạn đó đã bị xóa.

## 3. Đúng các giới hạn của COMMAND

Con áp các giới hạn **theo đúng thứ tự** mà `workload` áp cho COMMAND, dùng chung hàm:
1. hạ quyền: `setgroups`, gid, uid, capability (bounding, inheritable, ambient), `no_new_privs`. Đây là `drop_privileges` của [loopbox 03](03-privileges-seccomp.md);
2. `chdir` tới thư mục làm việc;
3. tìm lệnh trong `PATH` **của container**, không phải của host;
4. cài seccomp nếu container có seccomp. Seccomp cài sau cùng, để bộ lọc không chặn chính các syscall dùng khi dựng.

Không có đường riêng nào cho exec. Đổi chính sách cho COMMAND là exec đổi theo.

Rootfs chỉ đọc, hostname và IPC đều có sẵn nhờ namespace. Exec không phải làm gì thêm cho các thứ đó.

## 4. `exec.conf`: lấy giới hạn từ đâu

Giới hạn của COMMAND là kết quả của `create`: các cờ `--user`, `--cap-add`, `--seccomp`, `--read-only`, cộng với `USER`, `WORKDIR` và `ENV` của image. Exec không được tự tính lại từ những nguồn đó:
- image có thể đã được build lại;
- thứ tự ưu tiên (`--user` thắng `USER` của image, `--env` thắng `ENV`) sẽ phải viết hai lần.

Nên `create` ghi kết quả đã tính xong vào `exec.conf`, quyền `0600`, `fsync` trước khi tạo FIFO start:

```
uid=1000
gid=1000
caps=10
read_only=true
seccomp=true
cwd=/srv/app
env=PATH=/usr/bin:/bin
env=HOSTNAME=web
```

Bộ đọc cố tình khó tính:
- mỗi trường đúng một lần;
- không nhận khóa lạ;
- `cwd` phải là đường dẫn tuyệt đối;
- mỗi `env` phải có `=` và không có byte NUL;
- sai bất cứ điều gì thì exec **từ chối**, không đoán và không dùng giá trị mặc định.

Giá trị mặc định ở đây là chạy với uid 0 và đủ capability, nghĩa là một lỗi đọc file sẽ thành leo thang quyền.

Giá trị được escape (`\\` và `\n`). Nếu không escape, chỉ cần `--env 'X=a\nuid=0'` là biến môi trường đã tạo ra được một dòng `uid=0` mới. Với luật "mỗi trường một lần" thì dòng đó bị từ chối, nhưng escape làm cho chuyện này không thể xảy ra ngay từ đầu. Test `a_value_cannot_forge_a_line` kiểm đúng trường hợp đó.

Container tạo bằng loopbox cũ không có `exec.conf`. Exec báo rõ lý do thay vì chạy với quyền mặc định.

## 5. Bằng chứng

| Đòi hỏi | Test | Kết quả |
|---|---|---|
| exec chịu đúng giới hạn của COMMAND | `exec_gets_exactly_the_restrictions_of_command` | COMMAND và exec cùng chạy `loopbox probe` (in uid, gid, groups, 5 bộ capability, NoNewPrivs, Seccomp...). Hai bản in phải **bằng nhau** với ba cấu hình: mặc định; `--user 1000:1000 --cap-add NET_BIND_SERVICE`; `--seccomp unconfined --cap-add CHOWN` |
| exec thấy container, không thấy host | `exec_sees_the_container_not_the_host` | file COMMAND ghi trong `/tmp`, hostname, env, cwd, cgroup `0::/`, ≤ 6 pid và có pid 1, `/proc/net/dev` chỉ có `lo`, rootfs chỉ đọc |
| pid bị dùng lại | `a_reused_pid_is_not_entered` | sửa `init_pid` trong state thành pid của một `sleep` trên host: exec từ chối với "not the init", không vào namespace của host; sửa lại thì exec chạy bình thường |
| ENV, WORKDIR của image và biến mặc định | `create_runs_an_image_and_delete_removes_its_layer` | exec trong container tạo từ image thấy `GREETING`, `WHO`, `/srv/app`, `HOME=/root`, `HOSTNAME`, `PATH` |
| mã thoát và lỗi | `exit_status_and_errors` | 7, 127, 137; `created`, `stopped`, không tồn tại, `exec.conf` hỏng đều bị từ chối |
| tiến trình exec thuộc về container | `exec_processes_belong_to_the_container` | `cgroup.procs` tăng 2 (cha và con); cha chỉ còn `CAP_KILL` và `NoNewPrivs`; kill -9 cha thì con chết; `delete --force` giết exec đang chạy |
| `--net host` | `exec_into_a_host_network_container` | exec vào container dùng mạng của host vẫn chạy được |

Cộng cả bộ test cũ, loopbox có **101 test**, tất cả chạy dưới root trong WSL và trên CI.

Ở phía loopkube, `TestAgentOnLoopbox` có thêm ba pod chạy trên loopbox thật:
- `exec-ready`: readiness `test -e /bin/busybox` → pod Ready;
- `exec-unready`: readiness `false` → không Ready;
- `exec-dead`: liveness `false`, `failureThreshold` 2 → bị giết và chạy lại, `restartCount ≥ 1`.

**Mutation testing.** Runner của loopbox có thêm 23 mutant cho exec:
- bỏ kiểm cgroup, bỏ signal 0, không vào cgroup;
- bỏ từng cờ `NEWNS`, `NEWPID`, `NEWUTS`, `NEWCGROUP`, `NEWNET`;
- cho exec vào container chưa chạy;
- cha không tự hạ quyền, mất mã thoát, create không ghi `exec.conf`;
- con không hạ quyền, không seccomp, không `PDEATHSIG`, bỏ qua cwd, môi trường rỗng, mất biến mặc định;
- `exec.conf` không escape, nhận trường lặp, khóa lạ, cwd tương đối;
- CLI không bỏ `--`.

Kết quả là 22/23. Lần chạy đầu có bốn mutant sống, mỗi cái dạy một điều:
- **bỏ kiểm cgroup**: không test nào giả lập pid bị dùng lại. Đã thêm `a_reused_pid_is_not_entered`;
- **mất biến mặc định**: thiếu `PATH` thì con tự dùng PATH mặc định, nên không test nào thấy khác. Test image giờ in cả `HOME`, `HOSTNAME`, `PATH`;
- **luôn join network namespace**: đoạn code đặc biệt cho `--net host` là thừa, nên đã xóa (mục 2);
- **bỏ signal 0**: còn sống, và sẽ còn sống. Nó chỉ có tác dụng khi init chết và số pid được cấp lại cho tiến trình khác trong khoảng vài micro giây giữa `pidfd_open` và lúc đọc `/proc`. Không dựng được chuyện đó một cách chắc chắn trong test. Đoạn kiểm này là lớp phòng thủ có lý do rõ ràng, không phải code thừa.

## 6. So sánh

| | loopbox exec | runc exec | nsenter |
|---|---|---|---|
| chỉ tới container | pidfd + kiểm cgroup + signal 0 | pid trong state, kiểm thêm start time của tiến trình | số pid người dùng đưa, không kiểm gì |
| vào namespace | một `setns(pidfd, flags)` | `nsexec` viết bằng C, chạy trước Go runtime (Go đa luồng nên không setns được vào mount namespace) | `setns` lần lượt từng file `/proc/<pid>/ns/*` |
| giới hạn | đọc `exec.conf` do create ghi | `process.json` gửi kèm lệnh exec, mặc định lấy từ config của container | không có, giữ nguyên quyền của người gọi |
| cgroup | vào trước khi fork | vào trước khi fork | không đụng |
| tiến trình cha | chỉ còn `CAP_KILL` | ngồi chờ với quyền của runc | ngồi chờ với quyền của người gọi |

Khác biệt lớn nhất với runc: runc cho người gọi đưa vào **giới hạn mới** cho lệnh exec (`--cap`, `--user`, `--process`). Đó là thứ Docker cần cho `docker exec --privileged`. loopbox cố ý không cho làm việc đó, vì người duy nhất gọi exec là node agent, và agent chỉ cần một probe.

## 7. Giới hạn còn lại

- Chưa có `-t` (TTY) và chưa nối stdin. Probe không cần, một lệnh kiểu `kubectl exec -it` sẽ cần.
- Không có user namespace. Mọi thứ dựa vào uid, capability và seccomp, giống container của loopbox nói chung.
- Cần Linux ≥ 5.8 để `setns` nhận pidfd. Cả WSL và runner CI đều mới hơn mức đó.
