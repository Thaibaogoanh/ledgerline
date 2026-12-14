# loopbox 03: Siết quyền — capability, no_new_privs, user, rootfs chỉ đọc và seccomp tự viết

[Mục lục tài liệu](../README.md) · [loopbox 01](01-namespaces-pivot-root.md) · [loopbox 02](02-cgroups-v2.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [container.rs](../../loopbox/src/container.rs) (`drop_privileges`, `confine_init`, `protect_proc`), [seccomp.rs](../../loopbox/src/seccomp.rs), [probe.rs](../../loopbox/src/probe.rs); test [security.rs](../../loopbox/tests/security.rs).

Sau bài 01 và 02, container đã có thế giới riêng và giới hạn tài nguyên riêng, nhưng tiến trình bên trong **vẫn là root với đủ 41 capability**. Nó vẫn `mount` được, nạp module kernel được, và ghi được vào `/proc/sysrq-trigger` để khởi động lại **máy host**. Bài này lấy đi những quyền đó.

## 1. Dùng thế nào

```bash
sudo loopbox run --rootfs ./rootfs --user 1000:1000 --read-only \
    --cap-add NET_BIND_SERVICE -- /bin/server --port 443
```

| Tùy chọn | Mặc định | Ý nghĩa |
|---|---|---|
| `--user UID[:GID]` | `0` (root) | Chạy lệnh bằng user dạng số. Không ghi GID thì GID = UID, **không** phải 0 |
| `--cap-add CAP` | không có capability nào | Giữ lại đúng một capability, ví dụ `NET_BIND_SERVICE`; lặp lại được |
| `--read-only` | tắt | `/` chỉ đọc; `/tmp` là tmpfs mới, mất khi container dừng |
| `--seccomp default\|unconfined` | `default` | Bộ lọc syscall ở mục 6 |

Luôn bật, không có tùy chọn tắt: `no_new_privs`, che các file nguy hiểm trong `/proc`, init chỉ giữ `CAP_KILL`.

`loopbox probe` in ra quyền của chính nó và thử vài syscall. Chạy nó **bên trong** container để xem container thật sự được gì (giống công cụ `amicontained`). Test dùng nó làm "mắt".

## 2. Capability: root bị chia thành 41 mảnh

Từ Linux 2.2, đặc quyền của root được chia thành các **capability**:
- `CAP_CHOWN` đổi chủ file;
- `CAP_NET_BIND_SERVICE` mở cổng dưới 1024;
- `CAP_SYS_ADMIN` là "gần như mọi thứ": mount, tạo namespace…;
- `CAP_KILL` gửi signal cho tiến trình của user khác.

Mỗi tiến trình có năm tập:

| Tập | Ý nghĩa |
|---|---|
| **Effective** | Đang dùng; kernel kiểm tra tập này |
| **Permitted** | Được phép bật lên Effective |
| **Inheritable** | Được giữ qua `execve`, nếu file chương trình cũng cho phép |
| **Bounding** | Trần: không lần `execve` nào cho vượt quá. Chỉ bỏ được, không thêm lại được |
| **Ambient** (Linux 4.3) | Được giữ qua `execve` **cho user không phải root**, với chương trình bình thường |

**Mặc định loopbox không giữ capability nào.** Docker giữ 14 cái (`CHOWN`, `DAC_OVERRIDE`, `SETUID`, `NET_RAW`…). Pod Security mức `restricted` của Kubernetes đòi `drop: [ALL]` và chỉ cho thêm lại `NET_BIND_SERVICE`. loopbox theo phía Kubernetes: thiếu thì thêm bằng `--cap-add`, có lý do cho từng cái.

Test `root_without_capabilities_cannot_chown_but_can_when_granted` cho thấy root (uid 0) không có `CAP_CHOWN` thì **không** `chown` được, kể cả file của chính nó. Thêm `--cap-add CHOWN` thì được.

## 3. Thứ tự hạ quyền — chỉ có một thứ tự đúng

Trong workload, sau khi trả signal về mặc định, [`drop_privileges`](../../loopbox/src/container.rs) làm theo thứ tự sau:

| Bước | Việc | Vì sao phải ở vị trí này |
|---|---|---|
| 1 | `prctl(PR_SET_NO_NEW_PRIVS)` | Từ đây không `execve` nào được thêm quyền (mục 4) |
| 2 | Bỏ khỏi **bounding set** mọi capability không giữ | Việc này cần `CAP_SETPCAP`, nên phải làm khi còn là root đủ quyền |
| 3 | `PR_SET_KEEPCAPS`, rồi `setgroups([])`, `setresgid`, `setresuid` | Group phải đổi trước uid: khi uid khác 0 thì `CAP_SETGID` mất. Thiếu `KEEPCAPS` thì đổi uid sẽ xóa sạch Permitted và không thể giữ capability nào |
| 4 | `capset`: Effective = Permitted = Inheritable = đúng các capability được giữ | |
| 5 | Ambient = các capability đó | Với user khác root, đây là tập **duy nhất** sống sót qua `execve` của một chương trình bình thường. Test kiểm `--user 1000 --cap-add NET_BIND_SERVICE` cho ra `0000000000000400` ở cả năm tập |
| 6 | `chdir`, tìm lệnh trong `PATH` | Chạy với quyền của user thật, để kết quả đúng như user thấy |
| 7 | Cài bộ lọc seccomp | Cuối cùng, ngay trước `execve`: bộ lọc chỉ áp lên lệnh, không chặn các bước dựng của loopbox |
| 8 | `execve` | |

**Với root (uid 0)** thì sau `execve`, kernel cho Permitted = Inheritable ∪ Bounding. Vì vậy bỏ khỏi bounding set (bước 2) là thứ thực sự giới hạn root.

## 4. no_new_privs và chương trình setuid

Một file có bit setuid-root (`chmod 4755`, chủ là root) làm **bất kỳ ai** chạy nó có euid 0. Đó là cách `sudo` và `passwd` hoạt động, và cũng là cách leo thang đặc quyền kinh điển trong container.

`PR_SET_NO_NEW_PRIVS` cấm `execve` cấp thêm quyền: bit setuid và capability của file bị bỏ qua. Cờ này được kế thừa và không gỡ được.

**Test có đối chứng:**
- test chép binary loopbox thành `/bin/loopbox-suid`, chủ root, mode 4755;
- **trên host**, chạy nó bằng user `nobody` (không có `no_new_privs`) → `uid 65534 0 0 0`: euid thành 0, setuid có tác dụng;
- **trong container** với `--user 1000` → `uid 1000 1000 1000 1000`: bit setuid bị bỏ qua.

Không có bước đối chứng thì test này không chứng minh được gì. Ví dụ, busybox tự bỏ quyền setuid nên không dùng làm đầu dò được; đây chính là lý do `loopbox probe` ra đời.

`no_new_privs` còn là điều kiện để một tiến trình không có `CAP_SYS_ADMIN` được cài seccomp. Nếu không có điều kiện này, một bộ lọc có thể lừa một chương trình setuid, ví dụ bắt `setuid()` trả lỗi giả.

## 5. Root không capability vẫn nguy hiểm: `/proc`

uid 0 không còn capability nào **vẫn là chủ** của mọi file thuộc root. Phần lớn file trong `/proc` chỉ kiểm quyền file (mode), không kiểm capability:
- ghi `b` vào `/proc/sysrq-trigger` → **host** khởi động lại;
- `/proc/sys/vm/drop_caches`, `/proc/sys/kernel/...` là các nút chỉnh của kernel **host**, không phải của container.

Vì vậy [`protect_proc`](../../loopbox/src/container.rs) luôn chạy, giống danh sách mặc định của runc:

| Đường dẫn | Xử lý |
|---|---|
| `/proc/sys`, `/proc/sysrq-trigger`, `/proc/irq`, `/proc/bus`, `/proc/fs` | Bind lên chính nó rồi remount **chỉ đọc** |
| `/proc/kcore` (bộ nhớ host dạng ELF core), `/proc/keys`, `/proc/timer_list`, `/proc/sched_debug`, `/proc/latency_stats`, `/proc/timer_stats` | Bind `/dev/null` đè lên |
| `/proc/acpi`, `/proc/scsi`, `/proc/asound` | tmpfs rỗng, chỉ đọc |

**Test an toàn tuyệt đối:**
- Test mở file để ghi bằng `( : > /proc/sysrq-trigger )`, tức là mở mà **không ghi byte nào**. Kể cả khi lớp bảo vệ bị thiếu, host không bị ảnh hưởng gì.
- Có chi tiết về busybox: chuyển hướng output của lệnh dựng sẵn đặc biệt `:` bị lỗi thì `ash` bỏ cả script (POSIX quy định vậy), nên phải bọc trong subshell `( )`.

**Remount giữ cờ cũ.** Remount chỉ đọc một bind mount phải nhắc lại các cờ `nosuid`, `nodev`, `noexec` đang có, nếu không là đang cố xóa chúng. loopbox đọc các cờ này bằng `statvfs` (các giá trị `ST_*` trùng với `MS_*` cho ba cờ này).

## 6. Seccomp: một chương trình BPF viết tay

Seccomp cho phép gắn một **chương trình BPF cổ điển** vào tiến trình. Kernel chạy nó ở **mọi** syscall, với đầu vào là `struct seccomp_data`:

```text
offset 0   int  nr      số hiệu syscall
offset 4   u32  arch    ABI đang gọi (AUDIT_ARCH_*)
offset 16  u64  args[6] tham số (little-endian: 32 bit thấp trước)
```

Giá trị trả về quyết định: cho chạy (`ALLOW`), trả về một errno (`ERRNO|n`), hay kill tiến trình (`KILL_PROCESS`).

**Chương trình của loopbox** ([seccomp.rs](../../loopbox/src/seccomp.rs), 75 lệnh):

```text
ld  arch            ; sai ABI → kill
jeq X86_64 ? +1 : 0
ret KILL_PROCESS
ld  nr              ; số có bit x32 → EPERM
jge 0x40000000 ? 0 : +1
ret ERRNO(EPERM)
jeq 165 (mount) ? 0 : +1 ; ret ERRNO(EPERM)   ← lặp lại cho 31 syscall
...
jeq 435 (clone3) ? 0 : +1 ; ret ERRNO(ENOSYS)
jeq 56 (clone) ? 0 : +3
ld  args[0]         ; cờ của clone
jset CLONE_NEW* ? 0 : +1
ret ERRNO(EPERM)
ret ALLOW
```

**Bốn chi tiết đáng chú ý:**

1. **Kiểm `arch` trước tiên.** Trên kernel x86_64, một tiến trình vẫn gọi được ABI i386 (`int 0x80`), với **bảng số hiệu khác**. Ví dụ `mount` là 21 thay vì 165. Bỏ qua bước này thì mọi luật bên dưới đều bị né. Gặp ABI lạ thì kill luôn.
2. **ABI x32.**
   - Số hiệu x32 bằng số x86_64 cộng bit `0x40000000`, và **dùng chung giá trị `arch`**. Vì vậy kiểm `arch` không đủ: `mount` gọi qua x32 là `165 | 0x40000000`.
   - **Đo được trên máy dev:** khi tắt seccomp, gọi `getpid` qua x32 thành công (`ok`), tức kernel WSL 6.6 **có bật** x32. Đây là cửa thật, không phải lý thuyết.
   - Tôi từng ghi trong test rằng kết quả sẽ là `ENOSYS` và test đã đỏ; giờ test chấp nhận cả hai, tùy cấu hình kernel.
3. **`clone3` → `ENOSYS`.**
   - `clone` nhận cờ trong thanh ghi, nên BPF đọc được và chặn được các cờ `CLONE_NEW*`.
   - `clone3` nhận cờ trong một struct **trong bộ nhớ**, mà seccomp không đọc được.
   - Trả `ENOSYS` thì glibc (≥ 2.34) tự quay về dùng `clone`, rơi vào luật kiểm cờ. Docker và Podman cũng làm vậy.
4. **Shocker (2014).** `open_by_handle_at` mở bất kỳ inode nào của filesystem host theo "handle", bỏ qua root của container. Đây là một trong những vụ thoát container đầu tiên. Bị chặn cùng với `name_to_handle_at`.

**Danh sách chặn (31 syscall):**

| Nhóm | Syscall |
|---|---|
| Mount, namespace | `mount`, `umount2`, `pivot_root`, `unshare`, `setns`, và `clone` có cờ `CLONE_NEW*` |
| Kernel | `init_module`, `finit_module`, `delete_module`, `kexec_load`, `kexec_file_load`, `bpf`, `perf_event_open`, `userfaultfd`, `iopl`, `ioperm`, `lookup_dcookie` |
| Đồng hồ, hệ thống | `settimeofday`, `clock_settime`, `adjtimex`, `clock_adjtime`, `reboot`, `swapon`, `swapoff`, `acct`, `quotactl`, `syslog` |
| Keyring | `keyctl`, `add_key`, `request_key` |
| Inode theo handle | `open_by_handle_at`, `name_to_handle_at` |

Phần lớn các syscall này vốn đã cần một capability mà container không có. Seccomp là **bức tường thứ hai**, cho hai trường hợp:
- một capability được cấp **có chủ ý**: test cấp `CAP_SYS_ADMIN` rồi vẫn thấy `mount`, `unshare` đều `EPERM`;
- một lỗi kernel bỏ sót bước kiểm capability.

**Danh sách chặn so với danh sách cho phép.**
- Docker dùng **danh sách cho phép**, khoảng 350 syscall: chặn mọi thứ không có tên trong đó, kể cả các syscall mới thêm vào kernel sau này.
- loopbox dùng danh sách chặn: ngắn, đọc và giải thích được từng dòng. Đổi lại, một syscall nguy hiểm mới thêm vào kernel sẽ **được phép** cho tới khi có người thêm vào danh sách.
- Đây là giới hạn đã biết.

**Kiểm chương trình BPF mà không cần kernel.** Unit test có một **trình thông dịch BPF** nhỏ (năm opcode, chặt chẽ về nhảy: nhảy quá cuối chương trình hay không kết thúc bằng `RET` thì đỏ, giống bộ kiểm của kernel). Nó chạy chương trình trên dữ liệu giả:
- mọi syscall bị chặn → `EPERM`;
- `read`, `write`, `execve`, `futex`… → `ALLOW`;
- ABI i386 và aarch64 → `KILL`;
- x32 → `EPERM`;
- `clone` kiểu `fork()` và kiểu `pthread_create` → `ALLOW`;
- `clone` với từng cờ `CLONE_NEW*` → `EPERM`.

Sau đó `loopbox probe` kiểm lại cùng các kết quả đó trên kernel thật.

**Chỉ có bảng số hiệu cho x86_64.** Trên aarch64, `--seccomp default` báo lỗi rõ ràng chứ không chạy mà không có bộ lọc.

## 7. Init chỉ giữ CAP_KILL

Init (PID 1 trong container) cần quyền root đầy đủ để dựng container (mount, `pivot_root`). Sau khi đã `fork` workload, nó chỉ còn hai việc là thu dọn tiến trình và chuyển tiếp signal. Vì vậy init tự hạ quyền:
- bật `no_new_privs`;
- bounding set và Effective/Permitted chỉ còn `CAP_KILL`.

`CAP_KILL` là cần thiết: workload chạy bằng user 1000 thì init (uid 0) chỉ gửi được signal cho nó nhờ capability này. Test kiểm cả hai điều:
- `/proc/1/status` có `CapEff 0000000000000020`;
- SIGTERM vẫn tới được trap của workload chạy `--user 1000`.

Nếu init giữ nguyên quyền, một workload bị chiếm sẽ thấy một tiến trình root đủ quyền ngay bên cạnh.

## 8. Rootfs chỉ đọc

`--read-only` remount `/` (vốn là một bind mount) thành chỉ đọc, rồi mount một tmpfs mới lên `/tmp` nếu image có thư mục này. Test kiểm:
- ghi vào `/` thất bại, ghi vào `/tmp` được;
- thư mục rootfs trên host không có file mới.

Không có `--read-only` thì container ghi **thẳng** vào thư mục rootfs trên host. A4 sẽ đặt overlayfs ở giữa để mỗi container có lớp ghi riêng.

## 9. Bằng chứng

**8 test bảo mật** chạy binary thật bằng root, cộng 7 unit test mới (4 cho chương trình BPF, 3 cho tham số dòng lệnh):

| Test | Chứng minh |
|---|---|
| `by_default_the_command_has_no_privileges_at_all` | uid 0, cả 5 tập capability bằng 0, không có group phụ, `NoNewPrivs 1`, `Seccomp 2`; `clone3` `ENOSYS`, x32 `EPERM`, `unshare` (user, net) `EPERM`, `mount` `EPERM` |
| `seccomp_stops_what_a_granted_capability_would_allow` | Có `CAP_SYS_ADMIN` và tắt seccomp → `mount` tới được kernel (`ENODEV`), `unshare` net thành công. Bật seccomp, cùng capability → tất cả `EPERM` |
| `a_non_root_user_keeps_exactly_the_capabilities_asked_for` | `--user 1000:2000 --cap-add NET_BIND_SERVICE` → uid/gid đúng, bit 10 ở cả 5 tập; `--user 1000` → gid 1000, không phải 0 |
| `setuid_programs_cannot_raise_privileges` | Đối chứng trên host: euid 0. Trong container: euid 1000 |
| `init_keeps_only_cap_kill` | init chỉ có `CAP_KILL`; SIGTERM vẫn tới workload chạy bằng user khác |
| `root_without_capabilities_cannot_chown_but_can_when_granted` | `chown` thất bại; có `--cap-add CHOWN` thì được |
| `read_only_root_with_a_private_tmp` | Không ghi được `/`, ghi được `/tmp`; rootfs trên host không đổi |
| `host_kernel_knobs_in_proc_are_out_of_reach` | Kể cả có `CAP_SYS_ADMIN`, không mở để ghi được `/proc/sysrq-trigger`, `/proc/sys/...`; `/proc/kcore` và `/proc/keys` rỗng trong container, còn nguyên trên host |

**Mutation testing: bắt được 49/49**, gồm 30 mutant của A1–A2 và 19 mutant mới của A3:
- workload thiếu `no_new_privs`;
- không bỏ bounding set;
- không đặt ambient, không bật keep-caps;
- không đổi user; GID mặc định thành 0;
- giữ đủ mọi capability;
- không cài seccomp;
- bộ lọc không kiểm `arch`, không kiểm x32, cho `clone3` nhận `EPERM` thay vì `ENOSYS`, không kiểm cờ của `clone`;
- `unshare` lọt khỏi danh sách chặn;
- init không hạ quyền, hoặc bỏ luôn cả `CAP_KILL`;
- không che `/proc`;
- bỏ qua `--read-only`, không mount tmpfs lên `/tmp`, remount mà không bật chỉ đọc.

**Nói thẳng về cách đọc kết quả:**
- **Một số mutant làm hỏng mọi container chứ không riêng phần bị sửa.**
  - Ví dụ bỏ `no_new_privs`: khi đó seccomp không cài được nữa, vì tiến trình không còn `CAP_SYS_ADMIN`. Mọi container đều lỗi lúc dựng.
  - Các mutant này bị bắt bởi bất kỳ test nào chạy trước. Kết quả "bị bắt" là đúng, nhưng không chứng minh được test riêng cho phần đó.
- **Mutant "bỏ `memory.oom.group`" của A2.**
  - Lượt này có thêm test hành vi `memory_limit_kills_the_whole_container` đỏ.
  - Tôi đã kiểm lại riêng:
    - trên code thật, test đó xanh 5/5 lần;
    - bỏ `memory.oom.group` mà chạy test đó **một mình** thì vẫn xanh 3/3 lần.
  - Vậy lần đỏ đó đến từ việc các test chạy song song, **không** phải một cách bắt lỗi đáng tin. Mutant này vẫn chỉ bị bắt chắc chắn nhờ test đọc lại giá trị file, như đã ghi ở [bài 02](02-cgroups-v2.md#9-bằng-chứng).

## 10. So với Docker và Kubernetes

| | loopbox A3 | Docker mặc định | Kubernetes, Pod Security `restricted` |
|---|---|---|---|
| Capability | Không có cái nào; `--cap-add` từng cái | 14 cái | Bắt buộc `drop: [ALL]`; chỉ được thêm `NET_BIND_SERVICE` |
| no_new_privs | Luôn bật | Tắt (bật bằng `--security-opt no-new-privileges`) | Bắt buộc `allowPrivilegeEscalation: false` |
| User | `--user` dạng số; GID mặc định bằng UID | Theo image, thường là root; `--user 1000` cho GID **0** nếu không có `/etc/passwd` | Bắt buộc `runAsNonRoot` |
| Seccomp | Danh sách chặn 31 syscall + `clone` có cờ namespace | Danh sách cho phép khoảng 350 syscall | Bắt buộc `RuntimeDefault` hoặc `Localhost` |
| Che `/proc` | Theo danh sách của runc | Có (runc) | Có (runc) |
| init | Có sẵn, chỉ giữ `CAP_KILL` | Không có, trừ khi `--init` | Không có |
| Rootfs chỉ đọc | `--read-only` | `--read-only` | `readOnlyRootFilesystem` (không bắt buộc) |

## 11. Giới hạn — cái lớn nhất trước

1. **Chưa có user namespace.** uid 0 trong container **là** uid 0 trên host. Nếu có một lỗi kernel cho thoát ra, kẻ tấn công là root của host. Mọi lớp ở bài này là để giảm khả năng thoát ra, không làm cho việc thoát ra vô hại. User namespace (rootless) sẽ làm ở cuối giai đoạn 6 nếu còn sức. Trước đó, cách tốt nhất là luôn chạy `--user` khác 0.
2. Không có AppArmor hay SELinux.
3. Seccomp là danh sách chặn, và chỉ có bảng cho x86_64 (mục 6).
4. `--user` chỉ nhận số, không đọc `/etc/passwd` trong image.
5. Remount chỉ giữ ba cờ `nosuid`, `nodev`, `noexec`.
