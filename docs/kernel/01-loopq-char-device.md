# kernel 01: loopq, hàng đợi thông điệp viết thành kernel module

[Mục lục tài liệu](../README.md) · [OS 04: process, thread, bộ nhớ ảo](../os/04-processes-threads-memory.md) · [OS 06: bên trong event loop (wait queue, epoll)](../os/06-event-loop-internals.md) · [loopbox 02: cgroup v2](../loopbox/02-cgroups-v2.md) · [loopbox 03: capability](../loopbox/03-privileges-seccomp.md)

Code: [loopq.c](../../kernel/loopq/loopq.c) (module), [loopq.h](../../kernel/loopq/loopq.h) (API cho user space), test [loopq_test.c](../../kernel/loopq/test/loopq_test.c), [init.sh](../../kernel/loopq/test/init.sh) (chạy trong máy ảo), [run-qemu.sh](../../kernel/loopq/test/run-qemu.sh), [build-kernel.sh](../../kernel/loopq/test/build-kernel.sh).

Đây là bài đầu của hướng kernel (milestone K1). loopbox và loopkube là code **user space** gọi vào kernel. Bài này đi qua phía bên kia của system call: code chạy **trong** kernel, nơi một con trỏ sai không cho ra segfault mà làm sập cả máy.

## 0. Làm gì, vì sao chọn bài này

`/dev/loopq` là một hàng đợi thông điệp dùng chung cho mọi tiến trình mở nó:

```c
int fd = open("/dev/loopq", O_RDWR);
write(fd, "hello", 5);          // xếp một thông điệp 5 byte
char buf[4096];
ssize_t n = read(fd, buf, sizeof buf);   // lấy thông điệp cũ nhất, nguyên vẹn: n == 5
```

Nó là họ hàng của loopmq: cùng ý tưởng hàng đợi, nhưng ở trong kernel. Một bài nhỏ như vậy đã chạm vào gần như mọi thứ một driver thật cần:

| Khái niệm | Ở đâu trong loopq |
|---|---|
| Đăng ký thiết bị, `file_operations` | `misc_register`, `loopq_fops` |
| Chép dữ liệu qua ranh giới user/kernel | `copy_from_user`, `copy_to_user` |
| Cấp phát trong kernel, tính tiền cho cgroup | `kmalloc(..., GFP_KERNEL_ACCOUNT)` |
| Khóa được ngủ | `struct mutex` |
| Ngủ chờ sự kiện, bị signal đánh thức | `wait_event_interruptible`, `-ERESTARTSYS` |
| `poll`/`epoll` | `poll_wait`, `EPOLLIN`/`EPOLLOUT` |
| `ioctl`, kiểm quyền | `_IOR`, `capable(CAP_SYS_ADMIN)` |
| Vòng đời module | `module_init`/`module_exit`, `.owner = THIS_MODULE` |

## 1. Chạy thử

Module **không bao giờ được nạp vào kernel của máy đang dùng**. Lỗi trong module là lỗi của kernel: một lần ghi lệch có thể làm hỏng dữ liệu của bất kỳ ai, hoặc treo máy. Nên mọi lần chạy đều diễn ra trong một máy ảo QEMU:

```bash
# một lần: tải Linux 6.12, kiểm SHA-256 với danh sách của kernel.org, build bản debug
bash kernel/loopq/test/build-kernel.sh ~/kernel
# mỗi lần đổi code: build module + test, khởi động QEMU, chạy, đọc kết quả
KDIR=~/kernel/linux-6.12 bash kernel/loopq/test/run-qemu.sh
```

`run-qemu.sh` tạo một initramfs nhỏ gồm busybox, `loopq.ko` và chương trình test, rồi khởi động kernel debug với initramfs đó làm `/`. [init.sh](../../kernel/loopq/test/init.sh) chạy với PID 1 trong máy ảo: nạp module, chạy test, kiểm log của kernel, in một dòng `RESULT: PASS` hoặc `RESULT: FAIL`, rồi tắt máy. Cả vòng mất khoảng 25 giây với KVM.

Kernel debug bật bốn công cụ, mỗi cái bắt một loại lỗi mà test thường không thấy:

| Tùy chọn | Bắt được gì |
|---|---|
| `KASAN` | Đọc/ghi ngoài vùng đã cấp phát, dùng vùng nhớ sau khi `kfree` (use-after-free). Mỗi lần truy cập bộ nhớ được kiểm qua "shadow memory". |
| `PROVE_LOCKING` (lockdep) | Hai khóa lấy theo thứ tự ngược nhau ở hai nơi (deadlock tiềm năng, kể cả khi lần chạy này không deadlock), lấy lại khóa đang giữ, mở khóa chưa lấy. |
| `DEBUG_KMEMLEAK` | Vùng nhớ không còn con trỏ nào trỏ tới mà chưa `kfree` (rò rỉ). |
| `DEBUG_ATOMIC_SLEEP` | Gọi hàm có thể ngủ trong lúc giữ spinlock hoặc trong ngữ cảnh ngắt. |

`init.sh` coi bất kỳ báo cáo nào của chúng trong `dmesg` là test hỏng.

## 2. Từ `open("/dev/loopq")` tới hàm của module

```
open("/dev/loopq")                        user space
  └─ syscall openat ───────────────────── ranh giới
     path lookup: /dev/loopq là inode thiết bị ký tự, số major 10 (misc), minor do kernel cấp
     chrdev_open → misc_open: tìm miscdevice theo minor
       → thay file->f_op bằng loopq_fops
       → try_module_get(THIS_MODULE)      (do .owner)
       → loopq_open → nonseekable_open
read(fd, ...)  → vfs_read → file->f_op->read == loopq_read
```

**misc device** là cách gọn nhất để có một thiết bị ký tự: kernel cấp sẵn major 10, module chỉ xin một minor (`MISC_DYNAMIC_MINOR`). `devtmpfs` tự tạo `/dev/loopq` khi `misc_register` thành công, với quyền `0666` lấy từ `.mode`.

**`.owner = THIS_MODULE`** quan trọng hơn vẻ ngoài. Mỗi file đang mở giữ một tham chiếu tới module, nên `rmmod` bị từ chối. Thiếu dòng này, `rmmod` chạy được khi một tiến trình vẫn đang mở file. Lần `read` kế tiếp sẽ nhảy vào vùng code đã bị giải phóng, và kernel oops. Test kiểm điều này: `exec 3<>/dev/loopq; rmmod loopq` phải thất bại. Mutant xóa dòng `.owner` bị bắt.

**`nonseekable_open`**: hàng đợi không có "vị trí". `lseek`, `pread`, `pwrite` trả `ESPIPE`, như với pipe.

## 3. Ranh giới user/kernel: `copy_from_user`

Con trỏ `buf` trong `write(fd, buf, n)` là địa chỉ trong không gian **của tiến trình**. Kernel không được tin nó:

- Nó có thể trỏ vào vùng chưa map: đọc sẽ page fault.
- Nó có thể trỏ vào vùng nhớ của kernel: nếu kernel đọc thẳng, user space vừa lấy được dữ liệu của kernel. Đây là loại lỗi bảo mật kinh điển.

`copy_from_user(dst, src, n)` kiểm `src..src+n` thuộc nửa user của không gian địa chỉ (`access_ok`), rồi chép. Nếu giữa chừng gặp page fault ở trang không hợp lệ, bảng **exception table** của kernel chuyển fault đó thành giá trị trả về "còn k byte chưa chép", thay vì oops. Module trả `-EFAULT`. Trên x86, phần chép còn bật tạm cờ SMAP (`stac`/`clac`): ngoài cửa sổ đó, kernel truy cập trang user là fault ngay. Nhờ vậy, một con trỏ user lọt vào code kernel bình thường không bị dùng nhầm.

Test `stats_and_bad_pointers` dùng một trang vừa `mmap` rồi `munmap`: `read`, `write`, `ioctl` đều phải trả `EFAULT`, và hàng đợi không đổi. Riêng `read`: thông điệp **vẫn ở đầu hàng**. Đó là lý do module chép thông điệp ra trong lúc còn giữ mutex, và chỉ gỡ nó khỏi danh sách sau khi chép xong. Một mutant gỡ trước rồi mới chép làm mất thông điệp khi gặp `EFAULT`, và bị bắt.

## 4. Cấp phát: `kmalloc` và `GFP_KERNEL_ACCOUNT`

```c
m = kmalloc(struct_size(m, data, n), GFP_KERNEL_ACCOUNT);
```

- `struct_size(m, data, n)` là `sizeof(*m) + n` có kiểm tràn số. Với `n` do người dùng đưa vào, phép cộng tràn sẽ cấp phát vùng nhỏ rồi chép vào vùng lớn: một lỗ hổng heap overflow cổ điển. Ở đây `n` đã bị chặn ở 4096, nhưng thói quen này rẻ.
- `GFP_KERNEL`: được phép ngủ để chờ bộ nhớ (reclaim). Chỉ dùng được trong ngữ cảnh tiến trình và khi không giữ spinlock.
- `__GFP_ACCOUNT` (phần `_ACCOUNT`): tính vùng nhớ vào **memory cgroup của tiến trình ghi**. Không có nó, một container có giới hạn `memory.max` 8 MiB ([loopbox 02](../loopbox/02-cgroups-v2.md)) vẫn có thể bắt kernel giữ hộ bộ nhớ ngoài giới hạn. Test trong `init.sh` đặt tiến trình ghi vào một cgroup riêng, ghi 4096 thông điệp 4000 byte (khoảng 16 MiB), và đòi `memory.current` của cgroup đó tăng ít nhất 12 MB. Đo được: tăng 33,8 MB với `__GFP_ACCOUNT` (KASAN làm mỗi object lớn hơn), 0,28 MB khi bỏ cờ này.

Test này hỏng hai lần trước khi đúng, và cả hai lần đều đáng nhớ:

1. **"Tăng 0 byte"**: kernel build bằng `x86_64_defconfig` không bật `CONFIG_MEMCG`, nên cgroup không có `memory.current` để đọc. Test giờ báo rõ khi thiếu bộ điều khiển memory, và build script bật `MEMCG`.
2. **Test qua cả khi code sai.** Bản đầu chỉ ghi 64 thông điệp và đòi tăng 200 KB. Mutation testing (§10) bỏ `__GFP_ACCOUNT` mà test vẫn qua. Lý do: memcg tính tiền theo **lô** (mỗi CPU giữ sẵn 64 trang, tức 256 KiB), và chỉ riêng việc khởi động tiến trình `dd` (page table, kernel stack) đã làm cgroup tăng khoảng 0,3 MB. Tín hiệu 256 KiB chìm trong nhiễu cùng cỡ. Cách sửa là làm tín hiệu lớn hơn nhiễu khoảng 50 lần. Bài học chung: một test đo lường chỉ có nghĩa khi ta biết nó **hỏng** với code sai.

Cấp phát và chép **trước khi** lấy khóa: cả hai có thể ngủ lâu (reclaim, page fault), và không ai cần xếp hàng chờ việc đó.

## 5. Khóa: vì sao mutex, không phải spinlock

Mọi trạng thái của hàng đợi (danh sách, các bộ đếm) nằm dưới một `struct mutex`.

| | mutex | spinlock |
|---|---|---|
| Khi phải chờ | Ngủ, nhường CPU | Quay vòng, chiếm CPU |
| Được ngủ khi đang giữ | Có | Không (lockdep và `DEBUG_ATOMIC_SLEEP` báo ngay) |
| Dùng trong ngắt | Không | Có (dạng `_irqsave`) |

`copy_to_user` có thể page fault, và page fault có thể ngủ (đọc trang từ swap). Nên nó không được nằm dưới spinlock, còn dưới mutex thì được. loopq không có code chạy trong ngắt, nên mutex là lựa chọn tự nhiên.

`mutex_lock_interruptible`: nếu tiến trình nhận signal trong lúc chờ khóa, hàm trả lỗi thay vì chờ tiếp. Tiến trình đang chờ khóa vẫn `kill` được.

Mutant "thêm vào danh sách sau khi nhả khóa" làm hai writer sửa `list_head` cùng lúc. Test nhiều writer/reader bắt nó: danh sách hỏng, hoặc thông điệp mất hay bị nhận hai lần, và `BUG_ON_DATA_CORRUPTION` (bật kiểm `list_add`/`list_del`) dừng kernel. Mutant "lấy mutex hai lần" bị lockdep báo `possible recursive locking`.

## 6. Ngủ và thức: wait queue

Khi hàng đợi rỗng, `read` phải **ngủ**, không quay vòng hỏi lại. Kernel có **wait queue** cho việc này: một danh sách các tác vụ đang chờ một điều kiện.

```c
/* reader */
if (wait_event_interruptible(q.readers, READ_ONCE(q.count) > 0))
        return -ERESTARTSYS;
/* writer, sau khi thêm thông điệp và nhả khóa */
wake_up_interruptible(&q.readers);
```

`wait_event_interruptible(wq, cond)` làm đúng thứ tự sau, để không mất lần đánh thức nào:

1. Thêm tác vụ hiện tại vào `wq`, đặt trạng thái `TASK_INTERRUPTIBLE`.
2. Kiểm `cond`. Nếu đúng: gỡ khỏi `wq`, trả 0.
3. Nếu có signal đang chờ: trả `-ERESTARTSYS`.
4. `schedule()`: nhường CPU. Tác vụ không chạy cho tới khi ai đó `wake_up`.
5. Quay lại bước 2.

Nếu đảo bước 1 và 2 (kiểm rồi mới đăng ký), một writer xen vào giữa sẽ gọi `wake_up` khi chưa có ai trong `wq`. Reader đăng ký sau đó và ngủ mãi dù hàng đợi có thông điệp. Đó là lỗi **lost wake-up**, kinh điển trong mọi hệ thống có ngủ/thức. Macro này đã làm đúng thứ tự cho ta.

Điều kiện đọc `q.count` **không giữ khóa** (`READ_ONCE`). Không sao, vì nó chỉ quyết định "có nên nhìn lại không". Sau khi thức, reader lấy khóa và kiểm lại `list_empty`, vì một reader khác có thể đã nhanh tay hơn. Vòng `for (;;)` trong `loopq_read` là vì vậy.

**Signal và `-ERESTARTSYS`.** Mã này không bao giờ tới user space. Nếu handler của signal được cài với `SA_RESTART`, kernel tự gọi lại `read`. Nếu không, chương trình thấy `EINTR`. Test `signal_interrupts` cài `SIGALRM` không có `SA_RESTART` và đòi `EINTR` sau 1 giây. Mutant thay bằng `wait_event` (không interruptible) làm `read` không bao giờ trả về: tiến trình kẹt ở trạng thái `D`, `kill -9` cũng không gỡ được, và test bị `timeout 120` cắt.

Mutant bỏ `wake_up_interruptible` ở phía writer làm reader đang ngủ không bao giờ thức. Test `blocking_read_wakes` treo và bị cắt bởi timeout.

**Giới hạn cố ý: thundering herd.** `wake_up_interruptible` đánh thức **mọi** reader đang chờ, dù chỉ có một thông điệp. Tất cả cùng tranh khóa, một người thắng, những người còn lại ngủ lại. Kernel có `wait_event_interruptible_exclusive` để chỉ đánh thức một tác vụ. Nhưng khi đó, nếu tác vụ được đánh thức lại bỏ đi vì signal, nó phải chuyển lần đánh thức cho người kế tiếp, nếu không thông điệp nằm đó mà không ai nhận. Đây là bài tập 2.

## 7. `poll` và epoll

```c
poll_wait(f, &q.readers, wait);
poll_wait(f, &q.writers, wait);
count = READ_ONCE(q.count);
if (count > 0)        mask |= EPOLLIN | EPOLLRDNORM;
if (count < capacity) mask |= EPOLLOUT | EPOLLWRNORM;
```

`poll_wait` **không ngủ**. Nó chỉ đăng ký "hãy báo tôi" trên wait queue. Với `poll(2)`, nó thêm một mục vào bảng của lời gọi poll. Với epoll, nó móc callback `ep_poll_callback` của epoll vào wait queue ([OS 06](../os/06-event-loop-internals.md) giải thích phía epoll). Sau đó hàm trả về trạng thái **hiện tại**. Nếu chưa có sự kiện, lời gọi `poll` ngủ. Khi writer gọi `wake_up_interruptible(&q.readers)`, mục đã đăng ký được gọi, và `poll`/`epoll_wait` thức dậy hỏi lại.

Phải đăng ký trước rồi mới nhìn trạng thái: cùng lý do với lost wake-up ở §6. Mutant bỏ `poll_wait` trên `q.readers` làm epoll không bao giờ thức khi có thông điệp mới, và bị test `epoll_from_another_process` bắt.

## 8. `ioctl`

```c
#define LOOPQ_IOC_STATS _IOR('q', 1, struct loopq_stats)
#define LOOPQ_IOC_PURGE _IO('q', 2)
```

`_IOR` mã hóa vào số lệnh: chiều dữ liệu (kernel → user), kích thước struct, "magic" `'q'` và số thứ tự. Nhờ vậy, gọi nhầm ioctl của thiết bị khác thường bị từ chối, thay vì được hiểu sai.

- **Lệnh lạ trả `-ENOTTY`** ("not a typewriter"), là quy ước cho "thiết bị này không hiểu lệnh đó". Đừng trả `-EINVAL`: chương trình dựa vào `ENOTTY` để biết một tính năng không có.
- **`struct loopq_stats st = {};`**: zero cả struct trước khi điền. Struct có lỗ đệm (padding) mà không zero thì các byte rác **từ stack của kernel** được `copy_to_user` ra ngoài. Đó là rò rỉ thông tin, có thể làm lộ địa chỉ kernel và vô hiệu hóa KASLR. Struct ở đây toàn `__u64` nên không có lỗ, nhưng thói quen này vẫn đáng giữ.
- **`PURGE` cần `CAP_SYS_ADMIN`.** `capable()` kiểm capability **hiệu lực** của tiến trình. Root trong một container loopbox mặc định không có capability nào ([loopbox 03](../loopbox/03-privileges-seccomp.md)), nên bị từ chối. Test chạy một tiến trình con `setuid(65534)` (nobody, mất hết capability) và đòi `EPERM`.
- `.compat_ioctl = compat_ptr_ioctl`: chương trình 32 bit trên kernel 64 bit cũng gọi được, vì struct không có con trỏ hay `long`, nên bố cục giống nhau ở cả hai chế độ.

## 9. Vòng đời module

`module_init(loopq_init)`:
1. Kiểm tham số `capacity` (1..65536). Sai thì trả `-EINVAL`, module không nạp, `/dev/loopq` không xuất hiện (test kiểm cả hai).
2. Khởi tạo mutex, danh sách, hai wait queue.
3. `misc_register` **cuối cùng**. Từ khoảnh khắc này, bất kỳ ai cũng có thể `open`, nên mọi thứ phải sẵn sàng trước.

`module_exit(loopq_exit)`: theo thứ tự ngược. `misc_deregister` trước (không còn lần `open` mới), rồi giải phóng các thông điệp còn trong hàng. Lúc này chắc chắn không file nào còn mở, nhờ `.owner`. Test nạp và gỡ module 50 lần, mỗi lần để lại một thông điệp, rồi đòi kmemleak không báo gì. Mutant bỏ việc giải phóng ở `exit` bị kmemleak bắt.

Tham số `capacity` có quyền `0444`: đọc được ở `/sys/module/loopq/parameters/capacity`, không ghi được lúc đang chạy. Nếu cho ghi, code đọc `capacity` ở nhiều chỗ không giữ khóa sẽ thấy hai giá trị khác nhau.

## 10. Kiểm chứng

12 test trong [loopq_test.c](../../kernel/loopq/test/loopq_test.c), chạy trong máy ảo (đo ngày 2026-12-27, kernel 6.12 debug, QEMU 8.2 với KVM trong WSL2, 4 vCPU):

| Test | Kiểm gì |
|---|---|
| `order_and_boundaries` | FIFO, ranh giới thông điệp giữ nguyên (khác pipe) |
| `sizes` | 4097 byte → `EMSGSIZE`; 0 byte → `EINVAL`; buffer nhỏ → `EMSGSIZE` và thông điệp còn nguyên |
| `nonblocking_empty_and_full` | `EAGAIN` khi rỗng và khi đầy, đúng `capacity` thông điệp |
| `no_seek` | `lseek`, `pwrite` → `ESPIPE` |
| `poll` | rỗng: chỉ `POLLOUT`; có: cả hai; đầy: chỉ `POLLIN` |
| `blocking_read_wakes` / `blocking_write_wakes` | ngủ thật (≥ 150 ms), được đánh thức bởi tiến trình khác |
| `signal_interrupts` | `EINTR` sau `SIGALRM` không có `SA_RESTART` |
| `stats_and_bad_pointers` | bộ đếm đúng; `EFAULT` không đổi trạng thái; ioctl lạ → `ENOTTY` |
| `purge_needs_cap` | `nobody` bị `EPERM`, root xóa được |
| `epoll_from_another_process` | epoll thức khi tiến trình khác ghi |
| `many_writers_and_readers` | 4 writer × 20.000 thông điệp, 4 reader, hàng đợi 8 chỗ: mỗi thông điệp đúng một lần, thứ tự của từng writer giữ nguyên, khoảng 0,5–1 giây |

Cộng thêm trong [init.sh](../../kernel/loopq/test/init.sh): tham số sai bị từ chối; `rmmod` bị từ chối khi file đang mở; gỡ module khi còn thông điệp; tính tiền cho memory cgroup (§4); nạp/gỡ 50 lần; kmemleak sạch; log kernel không có báo cáo nào của KASAN, lockdep, WARN hay BUG.

`checkpatch.pl --strict`, công cụ người duy trì kernel dùng để soát patch, chạy trong CI. Lần đầu nó báo một chỗ: mutex không có chú thích nói nó bảo vệ gì. Đã thêm.

**Mutation testing: 28/28.** Mỗi mutant là một lỗi cố ý cài vào `loopq.c`, chạy cả bộ trong QEMU, và đòi ít nhất một kiểm tra hỏng. Vài mutant đáng nhớ, và thứ bắt được chúng:

| Lỗi cài vào | Bị bắt bởi |
|---|---|
| Đọc `m->len` sau `kfree(m)` | KASAN: `slab-use-after-free in loopq_read` |
| Thêm vào danh sách sau khi nhả mutex | Danh sách hỏng dưới 4 writer, kernel dừng (`invalid opcode` từ `BUG_ON_DATA_CORRUPTION`) |
| Lấy mutex hai lần | lockdep |
| Bỏ `.owner = THIS_MODULE` | `rmmod` thành công khi file đang mở, kernel page fault khi nhảy vào code đã giải phóng |
| `read` không `kfree`, `exit` hay `PURGE` không giải phóng | kmemleak |
| `wait_event` không interruptible, quên `wake_up` | Test treo, bị `timeout` cắt |
| Bỏ `__GFP_ACCOUNT` | Test memcg, nhưng chỉ sau khi sửa (§4) |

Lần chạy đầu là 27/28. Mutant sống sót là `__GFP_ACCOUNT`. Lần chạy đó còn làm lộ hai chỗ khiến bộ test chậm khi có lỗi thật: kmemleak in hàng chục nghìn object qua cổng serial (mất vài phút, giờ chỉ đếm và in 40 dòng đầu), và khi `loopq_test` treo, các tiến trình con vẫn giữ file mở nên những bước sau chờ tới timeout 15 phút của QEMU (giờ tắt máy ảo ngay khi test hỏng).

Lần đầu lên CI, job đỏ dù mọi test qua. Kernel in lúc boot `RETBleed: WARNING: Spectre v2 mitigation leaves CPU vulnerable...`: đó là CPU của máy chạy CI, không phải lỗi của module. Nhưng chữ `WARNING:` khớp mẫu tìm lỗi. Máy ở nhà dùng CPU khác nên không thấy. `init.sh` giờ xóa log kernel (`dmesg -c`) trước khi nạp module, nên chỉ phán xét những gì xảy ra sau đó. Không thu hẹp mẫu thành `WARNING: CPU:` (dạng của `WARN()`), vì lockdep cũng báo bằng `WARNING: possible recursive locking detected`.

## 11. So với các thứ có sẵn trong Linux

| | loopq | pipe | POSIX message queue (`mq_open`) |
|---|---|---|---|
| Ranh giới thông điệp | Có | Không (luồng byte) | Có |
| Buffer nhỏ hơn thông điệp | `EMSGSIZE`, thông điệp còn | Đọc một phần | `EMSGSIZE`, thông điệp còn |
| Ưu tiên | Không | Không | Có (`mq_prio`) |
| Tên | Một hàng đợi toàn hệ thống | Không tên (hoặc FIFO trên đĩa) | Tên trong `/dev/mqueue`, có quyền theo từng hàng đợi |
| Ở đâu trong kernel | Module ngoài | `fs/pipe.c` | `ipc/mqueue.c` |
| Giới hạn tài nguyên | `capacity`, memcg | `pipe-max-size`, memcg | `RLIMIT_MSGQUEUE` theo user |

`ipc/mqueue.c` đáng đọc sau bài này: cùng các mảnh ghép (wait queue, `copy_from_user`, poll), nhưng thêm ưu tiên, namespace IPC (mỗi container có `/dev/mqueue` riêng) và cách đánh thức chính xác từng người chờ.

## 12. Giới hạn (cố ý)

- **Một hàng đợi cho cả hệ thống, quyền `0666`.** Ai cũng đọc được thông điệp của người khác, và làm đầy hàng đợi được (tối đa `capacity × 4 KiB`, tính vào cgroup của người ghi). Muốn nhiều hàng đợi thì mỗi `open` tạo một hàng đợi riêng qua `file->private_data`, hoặc làm như `mqueue` với một filesystem riêng.
- **Thundering herd** (§6).
- **Không theo namespace**: container nào cũng thấy cùng một hàng đợi. `mqueue` gắn hàng đợi vào IPC namespace.
- **Không có `mmap`, `splice`, `O_DIRECT`**: mọi byte đi qua một lần chép.

## Câu hỏi tự kiểm tra

1. Vì sao `copy_to_user` trong `loopq_read` nằm dưới mutex mà không làm hỏng gì, nhưng nếu đổi mutex thành spinlock thì kernel debug sẽ báo lỗi? Công cụ nào báo, với thông điệp gì?
2. Giải thích lost wake-up. Viết lại `wait_event_interruptible` bằng `prepare_to_wait`/`schedule`/`finish_wait`, và chỉ ra dòng nào, nếu đảo thứ tự, gây lỗi.
3. Bỏ `.owner = THIS_MODULE`. Mô tả chính xác chuyện gì xảy ra khi `rmmod` chạy lúc một tiến trình đang ngủ trong `loopq_read`.
4. Vì sao `-ERESTARTSYS` không bao giờ tới user space? Ai biến nó thành `EINTR`, hoặc gọi lại syscall?
5. Một container loopbox mặc định (không capability) chạy với `memory.max = 8M`. Nó ghi liên tục vào `/dev/loopq` với `capacity=65536`. Chuyện gì xảy ra với có và không có `__GFP_ACCOUNT`?
6. Vì sao `poll_wait` phải gọi **trước** khi đọc `q.count`?
7. `struct loopq_stats st = {};` và `struct loopq_stats st; memset(&st, 0, sizeof st);` khác gì nhau về việc xóa padding theo chuẩn C? Kernel chọn cách nào, và vì sao?

## Bài tập

1. **Mỗi lần open một hàng đợi.** Cấp phát một hàng đợi trong `loopq_open`, cất vào `file->private_data`, giải phóng trong `.release`. Test nào phải đổi? Khi `fork`, tiến trình con dùng chung hàng đợi với cha không?
2. **Đánh thức từng người một.** Đổi sang `wait_event_interruptible_exclusive` và `wake_up_interruptible` (với chờ độc quyền, hàm này chỉ đánh thức một tác vụ). Viết một test cho trường hợp tác vụ được đánh thức bị signal đúng lúc đó. Nếu thông điệp bị "bỏ quên", sửa bằng cách đánh thức người kế tiếp khi bỏ đi.
3. **Đo bằng ftrace.** Trong máy ảo, bật `function_graph` cho `loopq_read` và `loopq_write` (`/sys/kernel/tracing`), chạy test nhiều writer, và xem mỗi lần đọc tốn bao lâu, bao nhiêu phần trong đó là chờ khóa.
4. **Phá có chủ đích.** Đổi `kfree(m)` trong `loopq_read` lên trước `len = m->len` và chạy `run-qemu.sh`. Đọc báo cáo KASAN: nó chỉ ra dòng nào cấp phát vùng nhớ, dòng nào giải phóng, dòng nào dùng sau đó?
5. **Đọc mã nguồn.** So `loopq_read` với `mqueue_read_file` và `do_mq_timedreceive` trong `ipc/mqueue.c`. Kernel làm gì để đánh thức đúng một người chờ?
