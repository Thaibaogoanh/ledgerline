# kernel 02: task_io_stat, một system call mới

[Mục lục tài liệu](../README.md) · [kernel 01: loopq, kernel module](01-loopq-char-device.md) · [OS 04: process, thread, bộ nhớ ảo](../os/04-processes-threads-memory.md) · [loopdb 05: group commit](../loopdb/05-group-commit.md)

Code: hai patch cho Linux 6.12 trong [kernel/syscall/](../../kernel/syscall/):
- [0001](../../kernel/syscall/0001-sched-xacct-count-fsync-and-fdatasync-calls-per-task.patch): bộ đếm `syscfs`;
- [0002](../../kernel/syscall/0002-kernel-add-task_io_stat-system-call.patch): system call `task_io_stat`;
- test [task_io_stat_test.c](../../kernel/syscall/test/task_io_stat_test.c), [init.sh](../../kernel/syscall/test/init.sh), [run-qemu.sh](../../kernel/syscall/test/run-qemu.sh), [build-kernel.sh](../../kernel/syscall/test/build-kernel.sh).

Milestone K2 của hướng kernel. K1 là một **module**: code nạp vào kernel từ bên ngoài, chỉ dùng những hàm kernel cho phép module dùng. Bài này sửa **chính kernel**: thêm một system call vào bảng syscall, thêm một trường vào `task_struct`, sửa `fs/sync.c`. Việc này không làm được bằng module. Kết quả là một patch series theo đúng dạng người duy trì kernel nhận (`git format-patch`, `checkpatch.pl --strict` sạch, `Signed-off-by`).

## 0. Làm gì, vì sao chọn bài này

```c
long task_io_stat(pid_t pid, struct task_io_stat *buf, size_t size, unsigned int flags);
```

Hàm trả các bộ đếm I/O của một tiến trình:
- số byte và số lần gọi read/write;
- số byte thật sự đọc từ và ghi xuống thiết bị lưu trữ;
- **số lần gọi `fsync`/`fdatasync`**, một bộ đếm mới (`syscfs`, patch 0001).

Vì sao bộ đếm fsync: độ bền của Ledgerline xoay quanh fsync.
- loopdb gom nhiều commit vào một fsync (group commit, loopdb 05).
- loopmq fsync log trước khi trả lời producer.

Câu "mỗi giây loopdb fsync bao nhiêu lần, và mỗi lần chở bao nhiêu commit" hiện chỉ trả lời được bằng `strace -c` (chậm tiến trình đi nhiều lần) hoặc một chương trình eBPF. Với `syscfs`, nó là một phép chia của hai bộ đếm đọc từ bên ngoài, không đụng tới tiến trình.

Vì sao một system call, khi đã có `/proc/<pid>/io` (cùng các bộ đếm, trừ `syscfs`):

- **Không phải text.** `/proc/<pid>/io` cần ba syscall (`open`, `read`, `close`) và một lần parse cho mỗi lần đọc. Một agent theo dõi hàng nghìn tiến trình, đọc mỗi giây, trả cái giá đó hàng nghìn lần. Đo trong QEMU (kernel debug, xem §8): một lần gọi `task_io_stat` nhanh hơn đọc `/proc/<pid>/io` khoảng 70 lần (1,2 µs so với 81–84 µs, hai lần chạy). Kernel debug với KASAN làm mọi thứ chậm đi, nhất là chuỗi open/read/close/parse của `/proc`, nên trên kernel thường khoảng cách nhỏ hơn; con số chỉ để thấy bậc độ lớn, không phải benchmark.
- **Không cần `/proc`.** Trong container hay sandbox, `/proc` có thể không được mount, hoặc bị che.
- **Mở rộng được.** Thêm một trường vào `/proc/<pid>/io` có thể làm hỏng chương trình parse cứng số dòng. Struct có kích thước (§4) cho thêm trường mà không phá ai.

Bài này cũng là cách học các phần lõi mà module không đụng tới: bảng syscall và quy ước gọi, tra PID dưới RCU và đếm tham chiếu, kiểm quyền kiểu ptrace, seqlock, và ABI của struct mở rộng được mà `clone3` và `openat2` dùng.

## 1. Chạy thử

Như K1, kernel đã vá **chỉ chạy trong QEMU**:

```bash
# một lần: tải Linux 6.12, kiểm SHA-256, áp hai patch, build bản debug (KASAN, lockdep, kmemleak, Yama, RAM disk)
bash kernel/syscall/test/build-kernel.sh ~/kernel-syscall
# build test với header UAPI của kernel đã vá, khởi động QEMU, chạy, đọc kết quả
KDIR=~/kernel-syscall/linux-6.12 bash kernel/syscall/test/run-qemu.sh
```

- `build-kernel.sh` áp patch **một lần**, lên mã nguồn sạch. Nó ghi SHA-256 của bộ patch vào cây; patch đổi thì giải nén lại từ đầu, không áp chồng.
- `run-qemu.sh` chạy `make headers_install` trước. Test được build với **chính header mà user space sẽ thấy**: `<linux/task_io_stat.h>`, và `__NR_task_io_stat` trong `<asm/unistd_64.h>`. `headers_install` cũng kiểm header UAPI mới (không include header nội bộ của kernel, kiểu dữ liệu `__u64` chứ không phải `u64`).

Cả vòng (khởi động, 9 test, kmemleak, kiểm log) mất khoảng 30 giây với KVM trong WSL2. Build lại kernel sau khi sửa `kernel/task_io_stat.c` mất khoảng một phút. Sửa header trong `sched.h` thì gần như build lại toàn bộ: khoảng 13 phút trên 16 luồng.

## 2. Từ `syscall(463, ...)` tới `__do_sys_task_io_stat`

1. **User space** đặt số syscall vào `rax`, bốn tham số vào `rdi`, `rsi`, `rdx`, `r10` (không phải `rcx`: lệnh `syscall` ghi đè `rcx` bằng địa chỉ trả về), rồi chạy lệnh `syscall`.
2. **CPU** nhảy tới `entry_SYSCALL_64` (arch/x86/entry/entry_64.S). Đoạn assembly này cất mọi thanh ghi vào một `struct pt_regs` trên kernel stack, rồi gọi `do_syscall_64(regs, nr)`.
3. **`do_syscall_64`** kiểm `nr` nằm trong bảng, rồi gọi `sys_call_table[nr](regs)`.
4. **Bảng** được sinh lúc build từ [syscall_64.tbl](../../kernel/syscall/0002-kernel-add-task_io_stat-system-call.patch). Patch thêm một dòng:
   ```
   463	common	task_io_stat		sys_task_io_stat
   ```
   `common` nghĩa là dùng cho cả x86_64 và x32. 463 là số trống đầu tiên của 6.12, vì `mseal` là 462.
5. **`SYSCALL_DEFINE4(task_io_stat, pid_t, pid, ...)`** sinh ra ba hàm:
   - `__x64_sys_task_io_stat(const struct pt_regs *regs)`: hàm trong bảng. Nó lấy từng tham số từ `regs->di`, `regs->si`, ...
   - `__se_sys_task_io_stat(long, long, long, long)`: ép từng tham số về đúng kiểu, có mở rộng dấu (`pid_t` âm vẫn âm).
   - `__do_sys_task_io_stat(pid_t, ...)`: phần thân viết trong patch.

   Gọi qua `pt_regs` thay vì truyền thẳng thanh ghi là để giá trị rác trong các thanh ghi không dùng tới không lọt vào code C. Đây là một phần của cách chống Spectre từ kernel 4.17.
6. **Prototype** trong `include/linux/syscalls.h` (`asmlinkage long sys_task_io_stat(...)`) cho các nơi khác trong kernel và cho công cụ kiểm kiểu.

Giá trị trả về âm từ -1 đến -4095 là lỗi. glibc `syscall()` đổi nó thành `-1` và đặt `errno`.

## 3. Tìm tiến trình, giữ nó, kiểm quyền

```c
task = pid ? find_get_task_by_vpid(pid) : get_task_struct(current);
```

- **`vpid`**: số PID trong **PID namespace của người gọi**. Trong một container loopbox, PID 1 là init của container, không phải của máy. Dùng `find_task_by_pid_ns(pid, &init_pid_ns)` sẽ là lỗi bảo mật: container dò được tiến trình ngoài nó.
- **RCU và đếm tham chiếu.** `find_get_task_by_vpid` tìm trong bảng PID dưới `rcu_read_lock()`. Bảng này đọc không cần khóa; người ghi chờ mọi người đọc ra khỏi vùng RCU rồi mới giải phóng. Rồi nó tăng `task->usage` (`get_task_struct`) trước khi ra khỏi vùng RCU. Từ đó `task_struct` không bị giải phóng dù tiến trình thoát và bị thu hồi, cho tới `put_task_struct`. Hàm có thể ngủ ở `down_read_killable`, nên không thể giữ RCU suốt hàm: phải giữ bằng tham chiếu.
- **Thread ID cũng được.** Bảng PID chứa cả TID. Từ một thread, `task->signal` dẫn tới tiến trình của nó, nên `task_io_stat(tid)` cho số của cả tiến trình (test `threads_are_summed`).

**Quyền** giống hệt `/proc/<pid>/io` (`do_io_accounting` trong fs/proc/base.c):

```c
err = down_read_killable(&task->signal->exec_update_lock);
...
if (!ptrace_may_access(task, PTRACE_MODE_READ_FSCREDS))
	err = -EPERM;
```

- **`ptrace_may_access(..., PTRACE_MODE_READ_FSCREDS)`** cho phép khi một trong ba điều đúng:
  - người gọi đọc chính mình;
  - cùng uid và gid với đích (so với fsuid của người gọi), **và** đích dumpable;
  - người gọi có `CAP_SYS_PTRACE` trong user namespace của đích.

  Thêm vào đó, LSM (Yama, SELinux) có thể từ chối. Mức `READ` nhẹ hơn `ATTACH`: Yama `ptrace_scope=1` chỉ chặn ATTACH.
- **Dumpable** là cờ "tiến trình này có được dump core không". Kernel tắt nó khi một tiến trình đổi uid hoặc exec một file setuid: một chương trình vừa giữ quyền root có thể còn bí mật trong bộ nhớ. Test `permissions` có một tiến trình cùng uid nhưng `PR_SET_DUMPABLE 0`, và nó phải bị `EPERM`.
- **`exec_update_lock`.** Không có nó, có một kẽ hở thời gian (TOCTOU):
  1. kiểm quyền với tiến trình `cat` của chính mình: được;
  2. tiến trình đó `exec` một chương trình setuid root;
  3. đọc bộ đếm của chương trình root đó.

  `exec` giữ khóa ghi của `exec_update_lock` trong lúc đổi credentials, nên giữ khóa đọc suốt từ lúc kiểm tới lúc đọc thì kẽ hở này đóng lại. `_killable` để một `SIGKILL` vẫn giết được người gọi nếu `exec` kẹt.
- **`EPERM` chứ không phải `EACCES`** như `/proc` trả. `pidfd_getfd` và `process_madvise` cùng kiểm `ptrace_may_access` và trả `EPERM`. `EACCES` là lỗi của quyền trên file, mà ở đây không có file nào.

## 4. Cộng các thread: seqlock

Bộ đếm nằm ở từng thread (`task->ioac`), vì thread nào gọi `write` thì cộng vào chính nó, không cần khóa. Số của tiến trình là:

```
signal->ioac (của các thread đã thoát) + Σ ioac của các thread còn sống
```

Một thread thoát (`__exit_signal`) **chuyển** bộ đếm của nó vào `signal->ioac` rồi rời danh sách thread, trong cùng một vùng ghi của seqlock `signal->stats_lock`. Người đọc có thể đọc đúng lúc đó:
- thấy thread đã ở `signal->ioac` **và** vẫn còn trong danh sách: đếm hai lần;
- hoặc ngược lại: mất thread đó.

Seqlock giải quyết mà không bắt người ghi chờ:

```c
do {
	seq++;
	flags = read_seqbegin_or_lock_irqsave(&sig->stats_lock, &seq);
	alive = pid_alive(task);
	*acct = sig->ioac;
	__for_each_thread(sig, t)
		task_io_accounting_add(acct, &t->ioac);
} while (need_seqretry(&sig->stats_lock, seq));
```

- **Lần đầu đọc không khóa.** `seq` chẵn: đọc số thứ tự, đọc dữ liệu, đọc lại số thứ tự. Đổi rồi tức là có người ghi chen vào, và cả lần đọc bị vứt.
- **Lần thứ hai lấy khóa** (`seq` lẻ, `_or_lock`): không để người đọc thử lại mãi khi thread thoát liên tục.
- **`rcu_read_lock()` bao quanh** vì `__for_each_thread` đi một danh sách RCU.
- **`pid_alive`** được kiểm **trong** vòng lặp. `release_task` (thu hồi tiến trình) xóa `thread_pid` trong cùng vùng ghi đó. Kiểm bên ngoài thì một tiến trình bị thu hồi giữa lúc tra và lúc cộng sẽ trả về số chỉ gồm `signal->ioac`, thiếu thread cuối. Giờ nó là `ESRCH`, đúng như khi tra trễ hơn một chút.

Test `counts_while_threads_exit` kiểm đúng chuyện này. Một tiến trình tạo rồi join thread liên tục, mỗi thread một lần `write`, trong 2 giây. Một tiến trình khác đọc `syscw` liên tục và đòi hai điều:
- số **không bao giờ giảm** (mất thread);
- số không vượt quá số thread đã tạo (đếm hai lần).

## 5. Struct mở rộng được

```c
struct task_io_stat { __u64 rchar, wchar, syscr, syscw, syscfs,
		      read_bytes, write_bytes, cancelled_write_bytes; };
#define TASK_IO_STAT_SIZE_VER0 64
```

Đây là quy ước của `clone3`, `openat2`, `sched_setattr` và `statx`: **người gọi truyền kích thước struct của mình**. Kernel và chương trình được build ở hai thời điểm khác nhau, và cả hai chiều phải chạy:

| | kernel hiểu 64 byte, người gọi gửi | kết quả |
|---|---|---|
| chương trình cũ trên kernel mới | 64 (kernel sau này có 72) | kernel chép 64 byte đầu; người gọi không biết trường mới, không mất gì |
| chương trình mới trên kernel cũ | 72 | kernel chép 64 byte và **ghi số 0** vào 8 byte sau; trả về 64 để người gọi biết trường cuối không có thật |
| quá nhỏ | < 64 | `EINVAL`: không có trường nào của bản đầu tiên được bỏ |
| quá lớn | > 4096 | `E2BIG`: chặn vòng `clear_user` dài vô lý |

- **Trường mới chỉ được thêm vào cuối.**
- Mọi trường là `__u64`, nên không có padding: x86_64 và i386 có cùng bố cục, và không có byte rác nào của kernel lọt ra. Khi struct có padding, nó phải được `memset` (kernel 01, câu hỏi 7). `task_io_fill` vẫn `memset` để trường nào không có trong config (`CONFIG_TASK_XACCT=n`) là 0, không phải rác của stack.
- **Ngược với `copy_struct_from_user`.** Struct **vào** kernel thì đòi phần đuôi người gọi gửi thêm phải toàn 0, nếu không là `E2BIG`. Người gọi đang nhờ kernel làm một việc kernel không hiểu, nên phải từ chối. Struct **ra** khỏi kernel thì ngược lại: kernel tự ghi 0, vì người gọi chỉ đọc. Bản 6.12 chưa có `copy_struct_to_user` (helper đó có ở các bản sau), nên patch tự viết ba dòng tương đương.
- **`flags` phải là 0**, để sau này thêm cờ mà không phá ai. Kernel kiểm và báo `EINVAL` cho mọi bit lạ ngay từ đầu. Nếu bản đầu bỏ qua `flags`, sẽ có chương trình truyền rác vào đó, và không cờ nào dùng được nữa. `open()` là ví dụ đau: nó không kiểm cờ lạ, nên phải có `openat2`.

## 6. Bộ đếm fsync (patch 0001)

Bốn chỗ sửa:
- thêm `u64 syscfs` vào `struct task_io_accounting`, cạnh `syscr` và `syscw`, trong `CONFIG_TASK_XACCT`;
- `inc_syscfs()` trong `sched/xacct.h`;
- cộng `syscfs` trong `task_chr_io_accounting_add`, nơi thread thoát chuyển bộ đếm vào tiến trình;
- gọi `inc_syscfs(current)` trong `do_fsync`, đường chung của `fsync` và `fdatasync`.

Đếm khi file descriptor hợp lệ, kể cả khi file không có `fsync` (`/dev/null` trả `EINVAL`). `syscr` cũng đếm cả lần `read` lỗi: đây là số **lần gọi**, không phải số lần flush thành công. Không đếm `sync_file_range`, `msync`, `syncfs`, hay ghi qua `O_SYNC`/`O_DSYNC` (§9).

`syscfs` cũng không hiện trong `/proc/<pid>/io`. Thêm một dòng ở đó là một thay đổi ABI riêng, nên để một patch khác.

## 7. Các kiểu lỗi mà kernel debug bắt

Ngoài kiểm kết quả, mỗi lần chạy trong QEMU còn có:
- KASAN: đọc ngoài vùng, dùng `task_struct` sau khi giải phóng;
- lockdep: thứ tự khóa, mở khóa chưa lấy;
- `PROVE_RCU`: đi danh sách RCU không giữ RCU;
- kmemleak: quên `put_task_struct`.

Test `racing_exits` cho 4 thread gọi `task_io_stat` liên tục lên các tiến trình đang thoát với thread vẫn chạy, trong 3 giây. Mọi kết quả phải là 64 hoặc `ESRCH`.

## 8. Kiểm chứng

Mỗi lần CI chạy (và mỗi lần chạy tay ở §1):
- `checkpatch.pl --strict` sạch trên cả hai patch. Patch được đưa qua stdin: checkpatch coi một file mà git đang theo dõi là file mã nguồn chứ không phải patch (`git_is_single_file`), nên chạy thẳng trên `kernel/syscall/*.patch` trong repo này sẽ báo "trailing whitespace" ở mọi dòng ngữ cảnh trống. Lần push đầu CI đỏ vì đúng lỗi đó;
- `headers_install` nhận header UAPI mới;
- 9 test trong QEMU, rồi kmemleak quét hai lần và log kernel không có `BUG`, `KASAN`, `WARNING`, cảnh báo lockdep hay RCU.

| Test | Kiểm gì |
|---|---|
| `own_counters` | số đếm chính xác sau 7 lần ghi, 6 lần fsync (fd sai không tính), `pid 0` bằng `getpid()` |
| `threads_are_summed` | thread còn sống và thread đã thoát đều được cộng |
| `errors` | `flags`, pid âm, size nhỏ/lớn, `EFAULT` (cả đuôi ghi 0), tham số kiểm trước khi tra PID |
| `sizes` | struct 72 và 128 byte: 64 byte đầu đúng, đuôi là 0, trả 64 |
| `zombie` | zombie giữ số, khớp từng trường với `/proc/<pid>/io`, thu hồi xong là `ESRCH` |
| `permissions` | cùng uid, uid khác, không dumpable, con của mình, root có `CAP_SYS_PTRACE`; Yama `ptrace_scope=1` đang bật và vẫn đọc được tiến trình anh em cùng uid (kiểm `READ`, không phải `ATTACH`) |
| `storage_bytes` | 1 MiB ghi xuống ext2 trên RAM disk rồi đọc lại sau `drop_caches`: `write_bytes`/`read_bytes` là I/O khối thật, không phải `wchar`/`rchar` |
| `counts_while_threads_exit` | số không bao giờ giảm khi thread thoát liên tục (seqlock) |
| `racing_exits` | 4 thread đọc tiến trình đang thoát trong 3 giây: chỉ 64 hoặc `ESRCH` |

**Mutation testing.** 22 mutant, mỗi mutant sửa một chỗ trong hai patch (bỏ một kiểm tra, đổi một hằng, bỏ `put_task_struct`, `up_read`, `rcu_read_lock`, vòng thử lại của seqlock, ...), build lại kernel, chạy cả vòng trong QEMU. Kết quả: **20/22 bị bắt** (test hỏng, KASAN, lockdep hoặc kmemleak), 2 còn sống, giải thích bên dưới.

Đáng chú ý:
- Bỏ vòng thử lại của seqlock: 16 trong 593.799 lần đọc thấy số **giảm**, test `counts_while_threads_exit` bắt được. Đúng kịch bản ở câu hỏi 3.
- Bỏ `put_task_struct`: kmemleak báo `task_struct` (6720 byte) bị rò. Bỏ `up_read`: lockdep báo "lock held when returning to user space". Bỏ `rcu_read_lock`: lockdep báo mở khóa chưa lấy. Đây là những lỗi không test chức năng nào thấy, chỉ kernel debug thấy.
- Lần chạy đầu 18/22. `PTRACE_MODE_ATTACH` thay cho `READ` sống sót vì kernel không có Yama: không có LSM thì hai mức như nhau. `read_bytes` đổi chỗ `write_bytes` sống sót vì initramfs và tmpfs không có I/O khối, hai số luôn là 0. Đã thêm Yama, RAM disk và test `storage_bytes`, kiểm thêm tiến trình anh em trong `permissions`.
- Còn sống: `alive = true` và bỏ `if (!alive) return -ESRCH`. Hai mutant chỉ khác đúng khi tiến trình bị thu hồi **giữa** lúc tra PID và lúc cộng, một khe vài micro giây. Lúc đó `signal->ioac` đã có đủ số của mọi thread, nên mutant trả số cuối cùng (đúng) thay vì `ESRCH`. Không test nào ép được khe này một cách chắc chắn; cần chèn độ trễ vào kernel (fault injection) mới thấy.

## 9. So với các thứ có sẵn trong Linux

| | `task_io_stat` | `/proc/<pid>/io` | taskstats (netlink) | eBPF |
|---|---|---|---|---|
| Dạng | struct nhị phân, một syscall | text, `open`+`read`+`close` | netlink, đăng ký theo CPU | chương trình tự viết |
| Số fsync | có | không | không | đếm được (kprobe `do_fsync`) |
| Quyền | như `/proc/<pid>/io` | ptrace READ | `CAP_NET_ADMIN` cho chế độ theo dõi | `CAP_BPF` + `CAP_PERFMON` |
| Thread | cả tiến trình | cả tiến trình (`/proc/<pid>/task/<tid>/io` cho một thread) | từng thread, và khi thoát | tùy chương trình |
| PID bị dùng lại | có thể (§10) | có thể | không (sự kiện lúc thoát) | không |

Các syscall thật dùng cùng mẫu:
- `pidfd_getfd` và `process_madvise`: `ptrace_may_access` rồi `EPERM`;
- `clone3`, `openat2`, `sched_setattr`: struct có kích thước;
- `statx`: mask cho biết trường nào có thật, một cách khác để mở rộng.

## 10. Giới hạn (cố ý)

- **Chỉ x86_64.** Patch không thêm vào bảng syscall của arm64, riscv, ... (`scripts/syscall.tbl` và từng `arch/*/syscall*.tbl`). Một patch gửi lên mailing list phải thêm vào mọi bảng, để số syscall giống nhau trên mọi kiến trúc dùng bảng chung.
- **PID, không phải pidfd.** Giữa lúc người gọi biết PID và lúc gọi, tiến trình có thể đã thoát và PID được cấp cho tiến trình khác. Kernel mới hơn tránh chuyện này bằng pidfd (bài tập 1).
- **Không có trong `/proc/<pid>/io`, taskstats, `getrusage`.**
- **Không có man page, không có test kselftest.** Upstream đòi cả hai. Test ở đây chạy bằng script riêng (bài tập 4).
- **Không có KUnit.** Phần đáng test là ranh giới user/kernel và các tình huống đua giữa tiến trình. KUnit chạy trong kernel và không đi qua đường syscall, nên test user space trong QEMU phù hợp hơn.

## Câu hỏi tự kiểm tra

1. Vì sao `task_io_stat` phải lấy tham chiếu `get_task_struct` chứ không chỉ giữ `rcu_read_lock()` suốt hàm? Hàm nào trong thân có thể ngủ?
2. Một container loopbox gọi `task_io_stat(1, ...)`. Nó nhận số của tiến trình nào? Viết lại dòng tra PID sao cho thành lỗi bảo mật, và nói container dò được gì.
3. Bỏ vòng `need_seqretry` (đọc không khóa một lần rồi thôi). Mô tả một thứ tự sự kiện cho ra số **lớn hơn** số thật, và một thứ tự cho ra số **nhỏ hơn**.
4. Hai uid giống nhau, nhưng `task_io_stat` vẫn trả `EPERM`. Kể hai lý do có thể. Vì sao kernel tắt dumpable khi một tiến trình đổi uid?
5. Chương trình build với struct 72 byte chạy trên kernel này. Nó nhận gì trong 8 byte cuối, và giá trị trả về cho nó biết điều gì? Vì sao struct **ra** khỏi kernel không trả `E2BIG` khi đuôi khác 0, còn struct **vào** thì có?
6. Vì sao `exec_update_lock` được lấy **trước** `ptrace_may_access` và nhả **sau** khi đọc xong? Viết thứ tự ba bước của kẽ hở nếu bỏ khóa này.

## Bài tập

1. **pidfd.** Thêm cờ `TASK_IO_STAT_PIDFD`: khi có cờ, tham số đầu là một pidfd (`pidfd_open`) thay vì PID. Dùng `pidfd_get_task`. Test: mở pidfd, để tiến trình thoát và bị thu hồi, gọi lại: phải là `ESRCH` chứ không phải số của một tiến trình khác vừa nhận cùng PID.
2. **Đo group commit của loopdb.** Trong máy ảo, chạy loopdb với 1, 8, 64 client cùng commit, đọc `syscfs` và số commit mỗi giây, rồi vẽ số commit trên mỗi fsync. So với số loopdb tự đếm (loopdb 05).
3. **Đếm cả `O_SYNC` và `sync_file_range`.** Thêm hai bộ đếm (đừng gộp vào `syscfs`, vì ý nghĩa khác). Đặt `inc_*` ở đâu cho một lần ghi `O_DSYNC` được đếm đúng một lần? Tăng `TASK_IO_STAT_SIZE` lên 80, và chỉ ra test nào chứng minh chương trình cũ (64 byte) vẫn chạy.
4. **kselftest.** Chuyển [task_io_stat_test.c](../../kernel/syscall/test/task_io_stat_test.c) thành `tools/testing/selftests/task_io_stat/` theo `kselftest_harness.h` (`TEST`, `ASSERT_EQ`, ...), chạy bằng `make -C tools/testing/selftests TARGETS=task_io_stat run_tests`.
5. **Mọi kiến trúc.** Thêm syscall vào `scripts/syscall.tbl` và bảng của arm64, rồi build chéo cho arm64 (`ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-`) và chạy test trong `qemu-system-aarch64`. Struct có bố cục khác trên arm64 không?
