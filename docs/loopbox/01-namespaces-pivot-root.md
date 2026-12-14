# loopbox 01: Một tiến trình bị cô lập — namespace, `pivot_root` và init PID 1

[Mục lục tài liệu](../README.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [container.rs](../../loopbox/src/container.rs), [sys.rs](../../loopbox/src/sys.rs) (khai báo syscall bằng tay), [cli.rs](../../loopbox/src/cli.rs); test [isolation.rs](../../loopbox/tests/isolation.rs).

Đây là mốc A1 của loopbox. Mục tiêu: `loopbox run` chạy một lệnh mà lệnh đó chỉ thấy tiến trình, file, hostname và mạng của riêng nó.

Bài này nói về cô lập, chưa nói về giới hạn tài nguyên. cgroup là mốc A2.

## 1. Dùng thế nào

```bash
sudo loopbox run --rootfs ./rootfs --hostname ledger-db-0 -- sh -c 'hostname; ls /proc'
# ledger-db-0
# 1  2  ...   ← chỉ có tiến trình của container
```

| Tùy chọn | Ý nghĩa |
|---|---|
| `--rootfs DIR` | Thư mục trở thành `/` trong container |
| `--hostname NAME` | Hostname riêng (mặc định `loopbox`) |
| `--net none` / `--net host` | `none` (mặc định): network namespace riêng, chỉ có `lo` đã bật. `host`: dùng chung mạng với host |
| `--env KEY=VALUE` | Biến môi trường. Container bắt đầu với môi trường **sạch**, không nhận môi trường của host |
| `--cwd DIR` | Thư mục làm việc |

**Mã thoát** theo quy ước của Docker:
- mã thoát của lệnh;
- `128 + N` nếu lệnh chết vì signal N;
- `125` nếu dựng container thất bại;
- `126` nếu không thực thi được lệnh;
- `127` nếu không tìm thấy lệnh.

## 2. Container không phải máy ảo

Container chỉ là một tiến trình Linux bình thường mà kernel cho "nhìn thế giới" khác đi. Kernel cung cấp vài loại **namespace**; mỗi loại cô lập một thứ:

| Namespace | Cờ | Cô lập cái gì |
|---|---|---|
| mount | `CLONE_NEWNS` | Danh sách mount, tức là cây thư mục nhìn thấy được |
| PID | `CLONE_NEWPID` | Số tiến trình: tiến trình đầu tiên trong đó là PID 1 |
| UTS | `CLONE_NEWUTS` | Hostname |
| IPC | `CLONE_NEWIPC` | Shared memory và message queue của System V và POSIX |
| network | `CLONE_NEWNET` | Interface, IP, route, cổng |

Mọi thứ trong A1 đều làm bằng vài syscall: `unshare`, `fork`, `mount`, `pivot_root`, `umount2`, `sethostname`, `execve`. loopbox không có dependency nào. [sys.rs](../../loopbox/src/sys.rs) khai báo từng hàm C bằng tay (std của Rust vốn đã link libc) và chuyển kết quả `-1` thành `io::Error` mang `errno`.

## 3. Ba tiến trình

```text
loopbox (trên host)           unshare(chỉ PID), fork, rồi giám sát;
 │                            vẫn ở mọi namespace khác của host
 └─ init  (PID 1 bên trong)   unshare(mount, UTS, IPC, net, cgroup), mount,
                              pivot_root, hostname, bật lo; fork, rồi
                              thu dọn mọi tiến trình con và chuyển tiếp signal
     └─ workload (PID 2)      trả signal về mặc định, chdir, execve(lệnh)
```

**Vì sao chỉ PID namespace được tạo ở tiến trình giám sát.**
- `unshare(CLONE_NEWPID)` không đưa chính tiến trình gọi vào PID namespace mới; nó chỉ đổi namespace cho **con sinh ra sau đó**. Vì vậy con đầu tiên là PID 1.
- Các namespace còn lại thì có hiệu lực **ngay với chính tiến trình gọi**. Nếu tiến trình giám sát tự `unshare(CLONE_NEWNS)` rồi mới `fork`, init sẽ ở **cùng** mount namespace với nó, chứ không phải một bản sao.
- Khi đó, lúc init gọi `pivot_root`, kernel đổi root của mọi tiến trình trong namespace, **kể cả tiến trình giám sát**.
- Bản A1 đầu tiên mắc đúng lỗi này. Nó không lộ ra vì tiến trình giám sát chưa cần đọc file nào sau đó. Đến A2, lúc phải xóa cgroup ở `/sys/fs/cgroup` của host, nó báo ENOENT.
- Giờ init tự tạo các namespace đó. Test `supervisor_stays_in_the_host_namespaces` kiểm rằng tiến trình giám sát vẫn ở mount, net, UTS, IPC và cgroup namespace của host, với root là `/`.

**Vì sao loopbox phải chỉ có một luồng.** `fork` trong chương trình nhiều luồng chỉ sao chép luồng đang gọi. Nếu luồng khác đang giữ khóa của bộ cấp phát bộ nhớ, tiến trình con sẽ treo mãi. loopbox không bao giờ tạo luồng, nên con dùng tiếp std an toàn.

Đây cũng là lý do loopbox viết bằng Rust, không phải Go: runtime của Go luôn chạy nhiều luồng, nên runc phải nhúng một đoạn C (`nsexec`) chạy trước khi Go khởi động.

## 4. Dựng thế giới cho container (trong init)

Thứ tự trong [`setup`](../../loopbox/src/container.rs):

1. **`mount(NULL, "/", MS_REC | MS_PRIVATE)`.**
   - Trên hệ thống dùng systemd, `/` là mount *shared*: mount mới tạo ở bất kỳ namespace nào cũng lan ngược về host.
   - Thiếu bước này, `/proc` và `/dev` của container sẽ hiện ra trên host.
   - WSL để `/` ở chế độ *private* sẵn, nên trên WSL bỏ bước này không lộ gì. Máy CI Ubuntu (systemd) mới là nơi bước này thật sự có tác dụng.
2. **Bind rootfs lên chính nó.** `pivot_root` đòi root mới phải là một mount point.
3. **Mount `/proc` mới.**
   - procfs hiển thị tiến trình theo PID namespace **của tiến trình mount nó**. Vì vậy phải mount từ init (đã ở trong namespace mới), không phải từ loopbox ở host.
   - Nếu bind `/proc` của host vào thì container thấy toàn bộ tiến trình của host, và đọc được file của host qua `/proc/1/root`.
4. **`/dev` là một tmpfs riêng.**
   - Trong đó chỉ bind vào `null`, `zero`, `full`, `random`, `urandom`, `tty`, cộng các symlink `fd`, `stdin`, `stdout`, `stderr` và `/dev/shm`.
   - **Không bao giờ** bind `/dev` của host: trong đó có ổ đĩa (`/dev/sda`), `/dev/mem`, `/dev/kmsg`.
5. **`pivot_root`** (mục 5).
6. **`sethostname`**, và bật `lo` bằng ioctl `SIOCSIFFLAGS` (đúng ioctl mà `ifconfig lo up` dùng).
   - Một network namespace mới có `lo` ở trạng thái **tắt**: ngay cả `127.0.0.1` cũng không kết nối được.
   - loopdb và loopdb-tls sẽ nói chuyện với nhau qua `127.0.0.1`, nên bước này bắt buộc.

## 5. `pivot_root`, không phải `chroot`

`chroot` chỉ đổi điểm bắt đầu khi phân giải đường dẫn. Root cũ **vẫn được mount** trong namespace. Một tiến trình root bên trong có thể thoát ra bằng cách kinh điển: `chroot` lần nữa vào một thư mục con, rồi `cd ..` nhiều lần.

`pivot_root` đổi root thật của mount namespace. loopbox làm theo đúng trình tự runc dùng:

```text
old = open("/")             new = open(rootfs)
fchdir(new)
pivot_root(".", ".")        ← root cũ bị chồng lên cùng chỗ với root mới
fchdir(old)
mount(".", MS_SLAVE|MS_REC) ← để lệnh gỡ không lan ra ngoài
umount2(".", MNT_DETACH)    ← gỡ root cũ khỏi namespace
chdir("/")
```

`pivot_root(".", ".")` tránh phải tạo một thư mục `put_old` bên trong image. Sau `umount2`, root cũ **không còn mount ở đâu** trong namespace của container. Test kiểm điều này bằng cách đọc `/proc/self/mounts`: mọi mount point phải nằm trong danh sách mà loopbox tự tạo.

## 6. Vì sao cần init làm PID 1

Chạy thẳng lệnh làm PID 1 là lỗi kinh điển của container (tini và `docker run --init` ra đời vì nó). Có hai vấn đề:

1. **Zombie.**
   - Khi tiến trình cha chết trước con, con được giao cho PID 1 của namespace.
   - PID 1 phải `waitpid` để thu dọn con khi nó kết thúc. Nếu không, con thành zombie và chiếm một slot PID mãi mãi.
   - Một lệnh bình thường (Java, Python) không làm việc này.
2. **Signal bị bỏ qua.**
   - Kernel không gửi signal tới PID 1 của namespace nếu PID 1 không cài handler cho signal đó. Vì vậy `docker stop` gửi SIGTERM thì một tiến trình chưa cài handler sẽ không chết, phải đợi hết thời gian chờ rồi bị SIGKILL.

**Init của loopbox:**
- **Chặn** các signal cần chuyển tiếp (`HUP INT QUIT USR1 USR2 TERM WINCH`) và `SIGCHLD`, rồi nhận chúng bằng `sigwaitinfo`.
  - Không có handler bất đồng bộ nào, nên không phải lo hàm nào được phép gọi trong handler.
  - Kernel không bỏ signal đang bị chặn, kể cả với PID 1: nó giữ signal ở trạng thái chờ.
- Nhận `SIGCHLD` thì gọi `waitpid(-1, WNOHANG)` **cho tới khi hết**. `SIGCHLD` không xếp hàng: một lần nhận có thể ứng với nhiều con đã chết.
- Khi workload kết thúc, init thoát với đúng mã của nó. PID 1 thoát thì kernel SIGKILL mọi tiến trình còn lại trong namespace, nên container dừng khi lệnh chính dừng.

**Bẫy SIGPIPE của Rust.**
- Runtime của Rust đặt `SIGPIPE` thành *bị bỏ qua* lúc khởi động. Một signal bị bỏ qua **vẫn bị bỏ qua sau `execve`**.
- Thiếu bước reset, `yes | head` trong container sẽ không dừng như bình thường.
- Vì vậy workload trả mọi signal về mặc định và bỏ chặn hết trước khi `execve`.

**Ctrl-C không được chuyển tiếp hai lần.**
- Ctrl-C ở terminal được kernel gửi cho **cả nhóm tiến trình foreground**, gồm loopbox, init và workload.
- Nếu loopbox và init cũng chuyển tiếp nó thì workload nhận SIGINT hai lần.
- `sigwaitinfo` cho biết `si_code`: signal do kernel gửi có `si_code = SI_KERNEL`, signal do một tiến trình gửi qua `kill` có `SI_USER`. Chỉ loại thứ hai được chuyển tiếp.

**loopbox bị SIGKILL thì container chết theo.**
- Init gọi `prctl(PR_SET_PDEATHSIG, SIGKILL)`.
- Kernel cho SIGKILL này vào PID 1 vì nó đến từ namespace tổ tiên.
- Kết quả: không còn container chạy mà không ai giám sát.
- Còn một khe rất nhỏ: nếu loopbox chết **trước khi** init kịp gọi `prctl`, init không nhận được tín hiệu này. Ở A6 (vòng đời có state dir), container được thiết kế để sống tiếp khi loopbox chết, nên điều này sẽ được xét lại ở đó.

## 7. Báo lỗi từ bên trong container

Lỗi xảy ra trong init hay workload (mount thất bại, không tìm thấy lệnh) phải về được tới loopbox để in ra. Cách làm:

- Một pipe có `O_CLOEXEC`. Con ghi lỗi vào pipe rồi thoát.
- Nếu `execve` thành công, kernel tự đóng đầu ghi. loopbox đọc tới EOF:
  - không có gì nghĩa là lệnh đã chạy;
  - có chữ nghĩa là có lỗi.

runc cũng dùng cùng một kỹ thuật như vậy.

## 8. Bằng chứng

**14 test tích hợp** chạy binary thật với quyền root, trong rootfs dựng từ busybox tĩnh, cộng các unit test:

| Test | Chứng minh |
|---|---|
| `sees_only_its_own_processes` | `ls /proc` chỉ ra PID 1 và 2; PID 1 là init của loopbox |
| `every_namespace_is_new` | inode của cả 5 namespace khác host; `--net host` chỉ dùng chung net |
| `supervisor_stays_in_the_host_namespaces` | (thêm ở A2, hồi quy) Tiến trình giám sát vẫn ở mount, net, UTS, IPC, cgroup namespace của host, root là `/`; init thì không |
| `hostname_is_its_own` | Hostname riêng; hostname của host không đổi |
| `cannot_reach_host_files` | Đọc file host qua đường dẫn tuyệt đối, `/proc/1/root`, `/proc/self/root`, `../..` đều thất bại; `/` chỉ có nội dung của rootfs; không mount nào của host còn sót |
| `devices_work_and_dev_is_minimal` | `/dev` đúng 11 mục; `/dev/null` và `/dev/shm` dùng được |
| `reaps_orphans` | Tạo 100 tiến trình mồ côi: 0 zombie |
| `passes_exit_status_through` | Mã thoát 7, 0, 137 (SIGKILL), 127, 126, 125 |
| `setup_errors_are_reported` | rootfs không tồn tại, và `/` của host, đều bị từ chối kèm thông báo |
| `environment_is_clean` | Biến môi trường của host không lọt vào; `--env` và `--cwd` có tác dụng |
| `network_none_has_only_loopback_and_it_is_up` | Chỉ có `lo` và nó đang bật; `--net host` thấy interface của host |
| `sigterm_reaches_the_command` | `kill -TERM` gửi tới loopbox → trap trong container chạy, mã thoát 42 |
| `killing_loopbox_kills_the_container` | SIGKILL loopbox → init và workload đều chết trong vòng 5 giây |
| `refuses_without_root` | Chạy bằng `nobody` → từ chối, kèm lý do |

**Mutation testing: bắt được 17/17.** Mỗi mutant cố tình làm hỏng một bước, và có ít nhất một test đỏ:
- bỏ từng namespace;
- chỉ thu dọn workload, không thu dọn mồ côi;
- không chuyển tiếp signal, ở loopbox hoặc ở init;
- bỏ PDEATHSIG;
- không reset signal;
- để root cũ còn mount;
- không bật `lo`, không đặt hostname;
- nhận `/` làm rootfs;
- bỏ kiểm tra root;
- mã thoát sai cho trường hợp bị signal;
- lộ môi trường host;
- bind `/dev` của host.

**Hai bài học từ chính lần chạy mutation:**
- **Lần chạy đầu báo 10/17, kết quả này sai.**
  - Mutant "không có PID namespace" để lại một vòng lặp `sh` mồ côi. Nó nằm ngoài namespace nên kernel không dọn, và nó giữ pipe output khiến lệnh treo.
  - Một mutant khác lại khớp vào dòng comment thay vì vào code.
  - Bộ chạy đã sửa:
    - ghi output ra file;
    - mỗi lần chạy nằm trong một process group riêng và bị kill sau khi xong;
    - chỉ tính là "sống sót" khi đủ đúng 20 test pass.
  - Lần chạy lại sau khi sửa: 17/17, mỗi mutant bị đúng test mong đợi bắt.
- **Chính tiến trình mồ côi đó là minh họa sống cho mục 6:** không có PID namespace thì kernel không dọn tiến trình còn lại khi init chết.

CI chạy test với `sudo` trên máy ảo `ubuntu-24.04` dùng một lần. `LOOPBOX_REQUIRE_ROOT_TESTS=1` làm cho việc lặng lẽ bỏ qua test (khi không có quyền root) thành lỗi. Sau khi chạy, CI kiểm không còn tiến trình hay mount nào sót lại.

## 9. So với runc và Docker

| | loopbox A1 | runc / Docker |
|---|---|---|
| Ngôn ngữ, cách vào namespace | Rust một luồng, `unshare` rồi `fork` | Go + đoạn C `nsexec` chạy trước runtime Go, dùng `clone` |
| Đổi root | `pivot_root(".", ".")` rồi gỡ root cũ | Giống hệt (runc) |
| PID 1 | init có sẵn trong loopbox, luôn bật | Mặc định chạy thẳng lệnh; `--init` mới dùng tini |
| `/dev` | tmpfs, 6 thiết bị bind từ host | tmpfs, tạo device node bằng `mknod`, kèm `devpts` và device cgroup |
| `/sys` | Chưa mount | sysfs chỉ đọc |
| Cấu hình | Tham số dòng lệnh | OCI `config.json` (A7 sẽ đọc một tập con để đối chiếu với runc) |
| User namespace, rootless | Chưa có, cần root | Có |

## 10. Giới hạn, nói thẳng

- **Cần root.** Rootless (user namespace) để cuối giai đoạn 6, nếu còn sức.
- **Chưa giới hạn tài nguyên:** một fork bomb trong container vẫn hạ được host. Đây là việc của A2 (cgroup v2: `pids.max`, `memory.max`, `cpu.max`).
- **Chưa siết quyền:** tiến trình trong container vẫn là root với đủ capability, nên vẫn `mount` được. Đây là việc của A3 (bỏ capability, `no_new_privs`, seccomp).
- **rootfs dùng trực tiếp và ghi được:** container ghi gì vào thì thư mục rootfs trên host đổi theo. A4 sẽ dùng overlayfs.
- **Chưa có `/sys`, `/dev/pts`, chưa cấp TTY.**

## 11. Chạy test

```bash
# Linux (hoặc WSL), cần root và busybox tĩnh:
sudo apt-get install busybox-static
cd loopbox && cargo test --no-run && sudo -E env "PATH=$PATH" cargo test
```

Không có quyền root thì các test tích hợp in "skipped" và trả về xanh, trừ khi đặt `LOOPBOX_REQUIRE_ROOT_TESTS=1`.
