# kernel 03: fsynclat, đo độ trễ fsync bằng eBPF viết tay

[Mục lục tài liệu](../README.md) · [kernel 02: task_io_stat](02-task-io-stat-syscall.md) · [kernel 01: loopq](01-loopq-char-device.md) · [loopbox 03: seccomp BPF](../loopbox/03-privileges-seccomp.md) · [loopdb 05: group commit](../loopdb/05-group-commit.md)

Code trong [kernel/ebpf/](../../kernel/ebpf/):
- [fsynclat.c](../../kernel/ebpf/fsynclat.c): trình hợp dịch BPF nhỏ, bốn chương trình eBPF, nạp bằng `bpf(2)`, gắn vào tracepoint, đọc ring buffer;
- [fsynclat.h](../../kernel/ebpf/fsynclat.h): API (`fl_open`, `fl_stats`, `fl_poll`, `fl_close`) và bố cục dữ liệu chung giữa kernel và user space;
- [main.c](../../kernel/ebpf/main.c): công cụ dòng lệnh `fsynclat`;
- test [fsynclat_test.c](../../kernel/ebpf/test/fsynclat_test.c), [init.sh](../../kernel/ebpf/test/init.sh), [run-qemu.sh](../../kernel/ebpf/test/run-qemu.sh), [build-kernel.sh](../../kernel/ebpf/test/build-kernel.sh).

Milestone K3 của hướng kernel. K1 là code nạp vào kernel dưới dạng module, K2 sửa chính kernel. K3 là cách thứ ba để chạy code của mình trong kernel: **eBPF**. Chương trình được kernel kiểm (verifier) trước khi chạy, nên không làm sập kernel được, và không cần build lại kernel hay nạp module. Đây là cách các công cụ quan sát hiện đại làm việc (bcc, bpftrace, Cilium, Pixie, Parca).

## 0. Làm gì, vì sao chọn bài này

Ledgerline sống nhờ `fsync`: loopdb ghi WAL rồi `fsync` trước khi trả lời commit (loopdb 05). loopmq cũng vậy. K2 thêm bộ đếm **số lần** gọi fsync cho mỗi tiến trình. Câu hỏi tiếp theo là mỗi lần **mất bao lâu**. `fsynclat` trả lời câu đó:

```
$ fsynclat -m 0
Tracing fsync and fdatasync... Ctrl-C to end.
COMM                 PID     TID   FD CALL         LAT(us)   RET
dd                   158     158    1 fsync          665.2     0
dd                   159     159    1 fsync          888.2     0
dd                   160     160    1 fsync          911.0     0
dd                   161     161    1 fsync          468.9     0
dd                   162     162    1 fsync          385.2     0

fsync: 5 calls, mean 663.7 us
                    ns : count    distribution
    262144 -> 524287    : 2        |**************************              |
    524288 -> 1048575   : 3        |****************************************|

fdatasync: 0 calls, mean 0.0 us

errors 0, slow events dropped 0, calls not tracked 0
```

(Đây là output thật trong máy ảo QEMU của test, kernel debug có KASAN, fsync trên RAM disk ext2. Không phải số đo hiệu năng.)

- `-p PID`: chỉ một tiến trình;
- `-m US`: in từng lần gọi chậm hơn `US` micro giây (`-m 0`: in tất cả);
- cuối cùng in histogram log2 cho `fsync` và `fdatasync`, số lỗi, số sự kiện bị bỏ và số lần gọi không theo dõi được.

**Không dùng libbpf, không dùng clang.** Cách thường làm là viết chương trình BPF bằng C, biên dịch bằng `clang -target bpf`, rồi nạp bằng libbpf. Ở đây các chương trình được viết thẳng bằng **lệnh BPF** (như seccomp BPF của loopbox 03, nhưng là eBPF), và nạp bằng system call `bpf(2)`. Có hai lý do:
- theo nguyên tắc của dự án: không thư viện ngoài, tự làm phần lõi;
- thấy được những gì libbpf giấu: map được tạo thế nào, lệnh `ld_imm64` chở fd của map, verifier kiểm gì, chương trình được gắn vào tracepoint ra sao, ring buffer được đọc thế nào.

Cái giá: chương trình khó viết và khó đọc hơn nhiều so với C. Bài tập 1 viết lại bằng libbpf và CO-RE.

## 1. Chạy thử

```bash
# một lần: tải Linux 6.12, kiểm SHA-256, áp hai patch của K2, build bản debug có BPF
bash kernel/ebpf/test/build-kernel.sh ~/k3
# build công cụ và test với header UAPI của kernel đó, khởi động QEMU, chạy
KDIR=~/k3/linux-6.12 bash kernel/ebpf/test/run-qemu.sh
```

Như K1 và K2, chương trình BPF **không bao giờ được nạp vào kernel của máy build**, chỉ vào kernel debug trong máy ảo. CI chạy job `kernel / fsynclat eBPF in QEMU`.

Kernel là kernel của K2 (có `task_io_stat`) cộng các tùy chọn:
- `BPF_SYSCALL`: system call `bpf(2)`;
- `BPF_JIT`, **không** bật `BPF_JIT_ALWAYS_ON`: test chạy hai lần, với JIT và với trình thông dịch (`/proc/sys/net/core/bpf_jit_enable`);
- `FTRACE_SYSCALLS`: mỗi system call có tracepoint `sys_enter_*` và `sys_exit_*`;
- `BPF_EVENTS`, `PERF_EVENTS`: gắn chương trình BPF vào tracepoint qua perf event;
- `BPF_UNPRIV_DEFAULT_OFF`: người dùng thường không nạp được BPF (mặc định của các bản phân phối).

## 2. Thiết kế

```
sys_enter_fsync ─┐                          ┌─ sys_exit_fsync
sys_enter_fdatasync ┤  enter(op):            │  exit:
                 │  lọc tgid (config)       │  lấy và xóa entry của tid
                 │  start[pid_tgid] =       │  latency = now - ts
                 │     {now, fd | op<<32}   │  stats[op*64 + log2(latency)] += 1
                 └──────────► map "start" ──┘  stats[NS + op] += latency
                                               ret < 0 → stats[ERRORS] += 1
                                               latency >= min_ns → ring buffer
```

Bốn map:

| map | loại | khóa → giá trị | để làm gì |
|---|---|---|---|
| `fl_config` | `ARRAY`, 1 phần tử | 0 → `{tgid, min_ns}` | user space cấu hình trước khi gắn |
| `fl_start` | `HASH`, 10.240 phần tử | `pid_tgid` → `{ts, fd \| op << 32}` | lần gọi đang chạy, theo từng thread |
| `fl_stats` | `PERCPU_ARRAY`, 133 ô `u64` | ô → số | histogram, tổng độ trễ, lỗi, số bị bỏ |
| `fl_events` | `RINGBUF`, 64 trang | | từng lần gọi chậm (`struct fl_event`, 48 byte) |

Vài quyết định:
- **Khóa của `start` là `pid_tgid` (thread), không phải tgid.** Hai thread của cùng tiến trình có thể cùng đang fsync. Test `threads_on_every_cpu` chạy 8 thread trên 4 CPU.
- **`PERCPU_ARRAY` cho bộ đếm.** Mỗi CPU có bản riêng, nên `+= 1` không cần lệnh atomic và không có cache line bị tranh. User space cộng các bản khi đọc. Cái giá: đọc một ô trả về một giá trị cho mỗi CPU *có thể có* (`/sys/devices/system/cpu/possible`), không phải mỗi CPU đang chạy.
- **Ring buffer, không phải perf buffer.** `BPF_MAP_TYPE_RINGBUF` (Linux 5.8) là một buffer chung cho mọi CPU, giữ thứ tự sự kiện. Perf buffer là một buffer cho mỗi CPU. Chương trình *đặt chỗ* (`bpf_ringbuf_reserve`), ghi thẳng vào đó, rồi *nộp* (`bpf_ringbuf_submit`), nên không phải chép qua stack.
- **Lọc trong kernel.** Lần gọi của tiến trình không được theo dõi bị bỏ ngay ở enter, không tốn chỗ trong `start`.
- **Đếm cái không đo được.** `start` đầy (nhiều lần gọi đang chạy hơn số phần tử) thì lần gọi đó không đo được, nhưng được đếm vào `FL_UNTRACKED`. Ring buffer đầy thì sự kiện bị đếm vào `FL_DROPPED`. Công cụ đo không được âm thầm mất dữ liệu: test kiểm `calls + untracked == số lần gọi` và `nhận được + dropped == số sự kiện`.

## 3. Một trình hợp dịch BPF nhỏ

eBPF có 11 thanh ghi 64 bit: `r0` (giá trị trả về), `r1`–`r5` (tham số của hàm helper, bị xóa sau mỗi lần gọi), `r6`–`r9` (được giữ qua lần gọi), `r10` (con trỏ khung, chỉ đọc, stack 512 byte). Mỗi lệnh dài 8 byte (`struct bpf_insn` trong `<linux/bpf.h>`): mã lệnh, thanh ghi đích, thanh ghi nguồn, độ lệch 16 bit, hằng số 32 bit.

Các macro trong `fsynclat.c` dựng lệnh (`MOV_IMM`, `LDX`, `STX`, `CALL`, ...). Nhảy thì dùng nhãn: `jump(p, JMP_IMM(BPF_JEQ, R0, 0), out)` ghi lại chỗ cần vá, `here(p, out)` đặt nhãn, `finish()` tính độ lệch. Đếm độ lệch bằng tay là nguồn lỗi chính khi viết BPF thô.

Ví dụ, `stats[slot] += 1` (hàm `add_stat`):

```c
emit(p, ST(BPF_W, R10, S_SLOT, slot));     // *(u32 *)(r10 - 36) = slot   (khóa trên stack)
emit(p, MOV_REG(R2, R10));
emit(p, ALU_IMM(BPF_ADD, R2, S_SLOT));     // r2 = &khóa
ld_map(p, R1, m->stats);                   // r1 = map (lệnh 16 byte, chở fd của map)
emit(p, CALL(BPF_FUNC_map_lookup_elem));   // r0 = &stats[slot] của CPU này, hoặc NULL
jump(p, JMP_IMM(BPF_JEQ, R0, 0), skip);    // verifier bắt buộc kiểm NULL
emit(p, LDX(BPF_DW, R1, R0, 0));
emit(p, ALU_IMM(BPF_ADD, R1, 1));
emit(p, STX(BPF_DW, R0, R1, 0));           // không cần atomic: map per-CPU
```

`ld_map` là lệnh `BPF_LD | BPF_DW | BPF_IMM` với `src_reg = BPF_PSEUDO_MAP_FD`. Khi nạp, kernel thay fd bằng con trỏ tới map, và chương trình giữ một tham chiếu tới map. Vì vậy `fl_load_variant` đóng fd của map ngay sau khi nạp mà chương trình vẫn chạy được.

### 3.1. log2 không có vòng lặp

Ô của histogram là `floor(log2(latency))`. Vòng lặp trong BPF được phép từ Linux 5.3 nếu verifier chứng minh được nó dừng, nhưng cách rẻ nhất là tìm nhị phân, 6 bước cố định:

```
v = latency; slot = 0
for s in 32, 16, 8, 4, 2, 1:     // mở ra khi hợp dịch, không phải vòng lặp BPF
    if (v >> s) != 0: v >>= s; slot += s
```

bcc dùng đúng cách này (`bpf_log2l`). Test `every_call_as_an_event` kiểm nó chặt nhất. Với `-m 0`, mỗi lần gọi thành một sự kiện có độ trễ. Test tự tính ô cho từng sự kiện, dựng lại histogram, và so **từng ô** với histogram trong map. Bỏ bước `s = 1` (một mutant) làm lệch các ô lẻ.

### 3.2. Đọc tham số của tracepoint

Chương trình `BPF_PROG_TYPE_TRACEPOINT` nhận trong `r1` con trỏ tới bản ghi của tracepoint. Bố cục bản ghi có trong file `format`:

```
$ cat /sys/kernel/tracing/events/syscalls/sys_enter_fsync/format
        field:unsigned short common_type;       offset:0;       size:2; signed:0;
        ...
        field:int __syscall_nr; offset:8;       size:4; signed:1;
        field:unsigned int fd;  offset:16;      size:8; signed:0;
```

`field_of` đọc offset và size của `fd` (và `ret` của `sys_exit_*`) từ file này khi chạy, thay vì viết cứng 16. Bố cục đổi giữa các bản kernel, và đây là cách bcc và libbpf làm cho tracepoint.

Lưu ý `size:8` với kiểu `unsigned int`: bản ghi giữ **nguyên thanh ghi** 64 bit của tham số, còn kernel chỉ dùng 32 bit thấp (`SYSCALL_DEFINE1(fsync, unsigned int, fd)`). Chương trình cắt còn 32 bit (`<< 32`, `>> 32`) trước khi ghép `op` vào 32 bit cao. Lúc đầu tài liệu này ghi rằng phép cắt cần cho `fsync(-1)`, vì glibc mở rộng dấu. Mutation testing cho thấy điều đó sai: bỏ phép cắt mà test vẫn xanh. glibc truyền `int` với 32 bit cao bằng 0. Phép cắt vẫn cần, nhưng vì lý do khác: một lệnh `syscall(SYS_fsync, fd | rác << 32)` thô là `fsync(fd)` với kernel, và nếu không cắt thì rác đè lên `op`. Test giờ gọi đúng như vậy cho một nửa số fsync, và kiểm fd, loại của từng sự kiện.

`ret` của `sys_exit_*` luôn là `long` (8 byte). Bản đầu có một nhánh mở rộng dấu cho `ret` 4 byte. Nhánh đó không bao giờ chạy, và mutant của nó sống sót, nên nó bị xóa: loader giờ từ chối `ret` không phải 8 byte (`ENOTSUP`).

## 4. Verifier

Mọi chương trình đều qua verifier trước khi chạy. Verifier đi qua mọi đường có thể của chương trình, theo dõi kiểu của từng thanh ghi và ô stack (`scalar`, `map_value`, `map_value_or_null`, `ringbuf_mem`, `ptr_to_ctx`, ...), và từ chối nếu có đường nào làm sai. `fl_load_variant` nạp ba biến thể sai để xem nó làm việc:

| biến thể | lỗi | kết quả (Linux 6.12) |
|---|---|---|
| 1 | bỏ kiểm NULL sau `map_lookup_elem` | `EACCES`, `R0 invalid mem access 'map_value_or_null'` |
| 2 | `ringbuf_reserve` mà không `submit`/`discard` | `EINVAL`, `Unreleased reference id=...` |
| 3 | đọc một ô stack chưa ghi | **được nạp** khi người nạp có `CAP_PERFMON` |

Hai điều không như mình đoán, tìm ra khi test đỏ lần đầu:
- **Mã lỗi không phải luôn là `EACCES`.** Rò tham chiếu (biến thể 2) là `EINVAL` (`check_reference_leak`). Công cụ nên in log của verifier, không đoán theo errno. `prog_load_or_log` làm vậy: nạp lại với `log_level = 1` và in log khi thất bại.
- **Root được đọc stack chưa khởi tạo.** Lúc đầu biến thể 3 được viết để chứng minh verifier chặn lỗi này, và test đỏ vì chương trình được nạp. Ở Linux 6.12, verifier cho phép việc này khi người nạp có `CAP_PERFMON` (`bpf_allow_uninit_stack`), vì người đó vốn đã đọc được bộ nhớ kernel bằng `bpf_probe_read_kernel`. Giá trị đọc được là rác còn lại trên stack kernel. Người không có quyền đó thì vẫn bị chặn. Test giờ ghi lại đúng hành vi này, và biến thể 2 thay nó làm ví dụ bị từ chối.

Verifier còn bắt những thứ mà chương trình đúng phải làm: ring buffer record phải được nộp trên **mọi** đường (đường ring buffer đầy thì `r0` là NULL, không có gì để nộp), ctx chỉ được đọc đúng căn lề, thanh ghi `r1`–`r5` không dùng được sau một lần gọi helper, `r0` phải có giá trị trước `exit`.

## 5. Gắn vào tracepoint

```c
attr.type = PERF_TYPE_TRACEPOINT;
attr.config = <id trong events/syscalls/sys_enter_fsync/id>;
fd = perf_event_open(&attr, -1 /* mọi tiến trình */, 0 /* CPU 0 */, -1, PERF_FLAG_FD_CLOEXEC);
ioctl(fd, PERF_EVENT_IOC_SET_BPF, prog_fd);
ioctl(fd, PERF_EVENT_IOC_ENABLE, 0);
```

`cpu = 0` trông như chỉ theo dõi CPU 0, nhưng không phải vậy: chương trình được gắn vào chính tracepoint (danh sách chương trình của `trace_event_call`), và chạy trên mọi CPU đi qua tracepoint. libbpf làm đúng như vậy. Test `threads_on_every_cpu` ghim 8 thread vào 4 CPU và đếm chính xác 3.200 lần gọi. Chỉ cộng giá trị per-CPU của CPU 0 (một mutant) thì test đỏ.

**Thứ tự gắn**: chương trình exit trước, enter sau. Ngược lại thì một lần gọi bắt đầu giữa hai lần gắn sẽ có entry trong `start` mà không bao giờ có exit để xóa.

**Gỡ**: không có lệnh "detach". Đóng fd của perf event thì chương trình được gỡ khỏi tracepoint. Đóng fd của chương trình và map thì kernel giải phóng chúng (sau một RCU grace period). Test `unloaded_on_close` lấy ID của 4 chương trình (`BPF_OBJ_GET_INFO_BY_FD`), đóng, rồi kiểm `BPF_PROG_GET_FD_BY_ID` trả `ENOENT` cho cả 4. Quên đóng fd của perf event (một mutant) thì chương trình còn sống.

## 6. Đọc ring buffer

Ring buffer được `mmap` thành hai vùng:
- trang consumer (đọc/ghi): `consumer_pos`, do user space ghi;
- trang producer (chỉ đọc): `producer_pos`, rồi vùng dữ liệu, **ánh xạ hai lần liền nhau**. Nhờ vậy một bản ghi nằm vắt qua cuối vùng vẫn đọc được liền một khối.

Mỗi bản ghi có header 8 byte: độ dài, bit `BUSY` (đang được ghi), bit `DISCARD`. Bản ghi được làm tròn lên bội số của 8.

```c
prod = __atomic_load_n(prod_pos, __ATOMIC_ACQUIRE);
while (cons < prod) {
    len = __atomic_load_n(hdr, __ATOMIC_ACQUIRE);  // producer xóa BUSY bằng release
    if (len & BPF_RINGBUF_BUSY_BIT) break;          // đã đặt chỗ, chưa nộp: dừng, giữ thứ tự
    ... đọc bản ghi ...
    cons += round_up(len + 8, 8);
    __atomic_store_n(cons_pos, cons, __ATOMIC_RELEASE);  // trả chỗ cho producer
}
```

Đây là cặp acquire/release giống hàng đợi SPSC của exchange (Disruptor), nhưng producer nằm trong kernel. Nhiều CPU có thể cùng đặt chỗ (producer tự khóa bằng spinlock). Bản ghi đặt chỗ trước nằm trước, kể cả khi được nộp sau. Vì vậy consumer dừng ở bản ghi `BUSY` đầu tiên, không nhảy qua.

Test `ring_buffer_full` dùng ring buffer 1 trang (4.096 byte), không đọc trong lúc 1.000 lần fsync chạy:
- đúng 73 sự kiện được giữ (73 × (8 + 48) = 4.088 ≤ 4.096, bản thứ 74 cần 4.144);
- `73 + dropped == 1000`;
- sau khi đọc hết, 10 lần gọi tiếp theo vào đủ 10 sự kiện. Không trả `consumer_pos` (một mutant) thì buffer đầy mãi.

## 7. Kiểm chứng

[fsynclat_test.c](../../kernel/ebpf/test/fsynclat_test.c), 9 test, chạy hai lần trong QEMU (JIT, rồi trình thông dịch), kernel debug với KASAN, lockdep, kmemleak:

| test | kiểm |
|---|---|
| `counts_match_task_io_stat` | 500 `fsync`, 300 `fdatasync`, 7 `fsync(-1)` (`EBADF`), 5 `fsync` trên pipe (`EINVAL`): số lần gọi đúng theo từng loại, 12 lỗi, và **khớp `syscfs` của K2**: 805 = 812 − 7 (`EBADF` không tới `do_fsync`, `EINVAL` thì có). Không còn entry nào trong `start` |
| `filter_and_two_tracers` | hai tracer cùng lúc trên cùng tracepoint, một lọc theo PID, một không |
| `threads_on_every_cpu` | 8 thread ghim vào mọi CPU; với `max_inflight = 1`, `calls + untracked` vẫn bằng 3.200 |
| `every_call_as_an_event` | mỗi sự kiện đúng PID, TID, fd, loại, giá trị trả về, tên tiến trình, đúng thứ tự; độ trễ trong kernel ≤ thời gian user space đo quanh chính lần gọi đó; histogram dựng lại từ sự kiện = histogram trong map, từng ô; tổng độ trễ bằng nhau đến từng ns |
| `threshold` | ngưỡng `2^k` ns (k = 8, 12, ..., 24) báo đúng các lần gọi ở ô k trở lên; không ngưỡng thì không sự kiện nào |
| `ring_buffer_full` | §6 |
| `verifier` | §4 |
| `unloaded_on_close` | §5 |
| `unprivileged` | uid 65534 không nạp được gì (`EPERM`) |

Sau đó `init.sh` chạy chính công cụ: `fsynclat -m 0` trong khi `dd conv=fsync` chạy 5 lần, phải in đúng 5 dòng `dd` và `fsync: 5 calls`. Lần chạy đầu chỉ thấy 3: dưới KASAN, việc nạp 4 chương trình lâu hơn `sleep 1`. Công cụ giờ in `Tracing...` khi đã gắn xong, và `init.sh` đợi dòng đó. Cuối cùng kmemleak và log kernel phải sạch.

Mutation testing: 19 mutant, mỗi mutant chạy toàn bộ bộ test trong QEMU (cả JIT và trình thông dịch):
- trên chương trình BPF: bỏ bộ lọc, lọc theo TID, không ghi `op`, không cắt fd, không xóa entry, log2 thiếu bước cuối, hàng histogram sai kích thước, không cộng độ trễ, coi thành công là lỗi, bỏ ngưỡng, không đếm `dropped`, không đếm `untracked`, fd/op lấy từ sai ô stack, sự kiện không có tên tiến trình;
- trên loader: không trả chỗ cho ring buffer, chỉ cộng CPU 0, không so tên trường của tracepoint, không đóng perf event, không truyền ngưỡng vào map.

Lần đầu bắt được 17/20:
- 1 mutant không biên dịch được (`-Werror` bắt tham số không dùng), đã viết lại;
- "không cắt fd" sống sót, và tìm ra một giả định sai trong tài liệu (§3.2). Đã thêm test với rác ở 32 bit cao;
- "không mở rộng dấu `ret` 4 byte" sống sót vì nhánh đó là code chết, nên nhánh đó đã bị xóa.

Kết quả cuối: **19/19**. Mutant "không xóa entry" chỉ bị bắt sau khi thêm `fl_inflight()` (đếm entry còn lại trong `start`) vào test. Nếu không có nó, số đếm vẫn đúng, vì entry cũ chỉ bị ghi đè.

## 8. So với các công cụ có sẵn

- **bpftrace**: cùng việc trong 4 dòng:
  ```
  tracepoint:syscalls:sys_enter_fsync { @start[tid] = nsecs; }
  tracepoint:syscalls:sys_exit_fsync /@start[tid]/ {
      @ns = hist(nsecs - @start[tid]); delete(@start[tid]); }
  ```
  bpftrace sinh ra gần như cùng chương trình: một hash map theo tid, một histogram log2 trong map per-CPU. Cái bpftrace thêm là trình biên dịch từ ngôn ngữ của nó sang lệnh BPF (qua LLVM), đúng phần fsynclat làm bằng tay.
- **bcc**: `ext4slower`, `xfsslower`, `fileslower` in các thao tác file chậm (có cả fsync), và `biolatency` cho độ trễ ở tầng block. Chúng dùng kprobe trên hàm của từng filesystem (`ext4_sync_file`), nên thấy được tên file. fsynclat dùng tracepoint của syscall: ổn định giữa các bản kernel, không phụ thuộc filesystem, nhưng chỉ biết fd.
- **libbpf + CO-RE**: cách làm chuẩn hiện nay. Chương trình viết bằng C, biên dịch một lần, chạy trên nhiều bản kernel nhờ BTF (kiểu dữ liệu của kernel) và relocation lúc nạp. Nó cũng có `bpf_link` để gắn/gỡ rõ ràng, và "skeleton" sinh code nạp. Bài tập 1.
- **`strace -T`**: cũng đo được, nhưng bằng ptrace, dừng tiến trình ở mỗi syscall. Chậm hơn nhiều lần và đổi chính thứ đang đo. eBPF chạy ngay trong ngữ cảnh của tiến trình, không chuyển ngữ cảnh.

## 9. Giới hạn (cố ý)

- **Chỉ x86_64 và kernel có tracepoint syscall.** Bố cục bản ghi được đọc lúc chạy, nhưng chưa thử kiến trúc khác.
- **Chỉ biết fd, không biết tên file.** Lấy tên file cần đi qua `struct file` (kprobe và đọc bộ nhớ kernel, hay CO-RE).
- **`O_SYNC`/`O_DSYNC`, `sync_file_range`, `msync`, `io_uring` fsync không được đếm.** Chỉ đếm hai system call. Một lần ghi `O_DSYNC` cũng đồng bộ như fsync.
- **Entry trong `start` chỉ được xóa ở `sys_exit`.** Kể cả thread bị `SIGKILL` giữa fsync cũng đi qua đó: syscall trả về, tracepoint exit chạy, rồi tín hiệu mới được xử lý (`syscall_exit_to_user_mode`). Nhưng đường nào bỏ qua `sys_exit` cũng để lại entry cho tới khi tracer đóng. `BPF_MAP_TYPE_TASK_STORAGE` gắn entry với `task_struct` (tự mất khi thread thoát), nhưng cần BTF.
- **Chưa đo chi phí** của các chương trình trên mỗi lần fsync (bài tập 3). Với fsync 0,14–12 ms ở §10, chi phí cỡ µs của bốn chương trình không đổi kết quả, nhưng chưa được chứng minh.

## 10. Đo group commit của loopdb

Bài tập 4 của bài này, và câu hỏi còn bỏ ngỏ từ [loopdb 11](../loopdb/11-group-commit.md): mỗi fsync mất bao lâu, và bao nhiêu commit đi chung một fsync?

### 10.1. Cách đo

[groupcommit.sh](../../kernel/ebpf/test/groupcommit.sh) build `loopdb-bench` tĩnh (máy ảo không có libc), khởi động kernel của §1 trong QEMU, và [groupcommit-init.sh](../../kernel/ebpf/test/groupcommit-init.sh) chạy từng lượt:

```
fsynclat &                      # đợi "Tracing..."
loopdb-bench DIR 5 THREADS      # mỗi thread: begin, chèn 1 dòng 100 byte, commit bền
kill -INT fsynclat              # in histogram
```

Có hai filesystem:
- **virtio**: ext4 (tạo trên máy host, có journal) trên một đĩa virtio `cache=none`. QEMU mở file ảnh bằng `O_DIRECT`, và mỗi lệnh flush của máy ảo thành một `fdatasync` trên file đó ở máy host. Vậy fsync trong máy ảo đi tới đĩa thật của laptop (WSL2 → Hyper-V → NTFS → NVMe).
- **ram**: ext2 trên RAM disk 512 MiB. fsync chỉ là chép bộ nhớ, tức là chỉ tốn CPU.

`loopdb-bench` giờ in thêm số fsync mà **loopdb tự đếm** (`Stats::commit_fsyncs`). Commit dùng `fdatasync` (`sync_data`), còn checkpoint và lúc mở WAL dùng `fsync`. Vậy có ba nguồn số độc lập: loopdb đếm, fsynclat đo trong kernel, và số commit.

```bash
KDIR=~/k3/linux-6.12 LOOPDB=loopdb bash kernel/ebpf/test/groupcommit.sh   # REPEAT=3, SECONDS_PER_RUN=5
```

### 10.2. Kết quả

Đo ngày 2027-01-02, laptop Acer, WSL2, QEMU với KVM, 4 vCPU, kernel debug (KASAN, lockdep). 3 lượt × 5 giây mỗi cấu hình. Số là trung vị, trong ngoặc là thấp nhất đến cao nhất.

| FS | thread | commit/s | p50 commit | p99 commit | commit/fsync | fdatasync trung bình |
|---|---|---|---|---|---|---|
| virtio | 1 | 78 (75–78) | 13,2 ms | 17,2 ms | 1,00 | 12,3 ms |
| virtio | 8 | 325 (314–337) | 24,2 ms | 37,0 ms | 3,99 | 11,8 ms |
| virtio | 64 | 2.606 (2.297–3.234) | 18,1 ms | 80,6 ms | 25,6 | 8,2 ms |
| ram | 1 | 3.025 (1.661–3.256) | 0,24 ms | 1,35 ms | 1,00 | 0,14 ms |
| ram | 8 | 3.480 (3.241–3.589) | 2,04 ms | 7,94 ms | 1,02 | 0,13 ms |
| ram | 64 | 3.294 (3.178–3.418) | 17,0 ms | 56,9 ms | 1,02 | 0,14 ms |

**Số đếm khớp ở cả 18 lượt**: số `fdatasync` fsynclat thấy trong kernel bằng đúng `commit_fsyncs` của loopdb (ví dụ 375 = 375, 639 = 639, 17.591 = 17.591). Đây là lần đầu bộ đếm của loopdb được kiểm từ bên ngoài tiến trình.

### 10.3. Đọc kết quả

**Một thread: một fsync, một commit.** 78 commit/s ≈ 1 / 12,8 ms. fsync chiếm gần hết thời gian của một commit (12,3 trong 13,2 ms).

**8 thread: 4 commit mỗi fsync, không phải 8.** Theo giao thức của loopdb 11, nhóm tiếp theo là những giao dịch được append *trong lúc* fsync trước đang chạy. Với 8 thread chạy vòng kín (commit xong là bắt đầu giao dịch mới), trạng thái ổn định là **hai nhóm thay phiên**:

```
fsync #k   : phủ nhóm A (4 giao dịch)   | nhóm B (4) append, rồi chờ
fsync #k+1 : phủ nhóm B                 | nhóm A vừa được ACK, append, chờ
```

Mỗi commit chờ hai fsync: fsync đang chạy khi nó tới, rồi fsync của chính nó. Số đo khớp với mô hình này: p50 = 24,2 ms ≈ 2 × 11,8 ms, commit/fsync = 3,99 ≈ 8 / 2, và 4 commit mỗi ~12,3 ms là 325 commit/s.

**64 thread: 25,6 commit mỗi fsync**, ít hơn 32 (64 / 2). Phần append chạy tuần tự dưới slot ghi duy nhất, và dưới KASAN nó không còn ngắn so với fsync. Throughput vẫn gấp 33 lần một thread.

**RAM disk: không gom được gì.** fsync 0,14 ms, ngắn hơn thời gian CPU của một giao dịch dưới kernel debug. Khi leader fsync xong, thường chưa có ai append thêm, nên mỗi fsync chỉ phủ một commit (1,02). Throughput đứng yên ở ~3.300 commit/s dù thêm thread, và độ trễ chỉ tăng vì xếp hàng chờ slot ghi (p50 0,24 → 17 ms). Group commit chỉ có lợi khi fsync là phần đắt.

**fdatasync nhanh hơn khi nhiều thread** (12,3 → 8,2 ms). Đây là số của máy host, nằm ngoài tầm nhìn của máy ảo, nên chưa giải thích được (có thể host gom các flush). fsynclat chỉ thấy bên trong kernel của máy ảo.

### 10.4. Vì sao không phải n commit mỗi fsync

Muốn một nhóm chứa cả n giao dịch thì leader phải **chờ** trước khi fsync, để các giao dịch vừa được ACK kịp append. PostgreSQL có đúng nút này: `commit_delay` (µs chờ trước khi flush WAL), chỉ áp dụng khi có ít nhất `commit_siblings` giao dịch khác đang mở. loopdb cố ý không chờ (loopdb 11 §2), để một client đơn lẻ không bị chậm thêm. Bảng trên cho thấy cái giá: ở 8 thread, độ trễ là 2 fsync thay vì 1 + thời gian chờ. §11 thử đúng nút này. Nếu leader chờ đủ lâu để các giao dịch vừa được ACK kịp append (dưới kernel debug, mỗi giao dịch cần khoảng 0,3 ms CPU: RAM disk cho ~3.300 commit/s), nhóm có thể gần gấp đôi, và throughput cũng vậy. Cái giá là commit đơn lẻ chậm thêm đúng khoảng chờ đó. Đó là câu hỏi 6 dưới đây.

### 10.5. Giới hạn của phép đo

- Kernel debug: KASAN làm phần CPU chậm nhiều lần. Các hàng `ram` là số của kernel debug, không phải của máy thật.
- `virtio` đo cả đường QEMU → WSL2 → Hyper-V → NTFS. Nó không phải số của một ổ đĩa, và dao động theo tải của Windows.
- Chỉ đo storage engine (`loopdb-bench` trong tiến trình), không qua SQL và TCP như loopdb 11 §7.

## 11. Thử `commit_delay`

§10.4 đặt câu hỏi: nếu leader chờ một chút trước khi fsync thì sao? Giờ loopdb có đúng hai nút của PostgreSQL:

- `Options::commit_delay` (mặc định 0, tức không bao giờ chờ). `loopdb-server --commit-delay-us`, `loopdb-bench --commit-delay-us`;
- `Options::commit_siblings` (mặc định 5, như PostgreSQL): chỉ chờ khi có ít nhất ngần ấy giao dịch ghi **khác** đang mở.

### 11.1. Cách làm

Trong `wait_durable`, thread vừa trở thành leader đặt `syncing = true`. Nếu `commit_delay > 0` và số giao dịch ghi khác đang mở đạt `commit_siblings`, nó nhả mutex và ngủ. Sau đó nó mới chốt `goal` và fsync.

```rust
st.syncing = true;
if !delay.is_zero() {
    let others = self.writers_active.load(SeqCst).saturating_sub(1);
    if others >= self.opts.commit_siblings {
        self.commit_delays.fetch_add(1, Relaxed);
        drop(st);
        std::thread::sleep(delay);   // người khác append, rồi ngủ như follower
        st = lock(&self.state);
    }
}
let goal = Snapshot { mx: st.mx, .. };   // chốt SAU khi chờ: phủ cả những gì vừa append
```

Vài điểm:
- **"Đang mở" đếm thế nào.** `writers_active` tăng khi `begin_write` bắt đầu (kể cả lúc còn chờ slot ghi), và giảm khi `WriteTxn` bị drop, tức sau khi commit hay rollback đã chờ xong fsync của nó. Một guard (`Active`) giảm lại nếu `begin_write` thất bại (`Busy`, `Broken`). Leader trừ chính nó ra.
- **Vẫn an toàn.** `goal` vẫn được chốt trước khi fsync bắt đầu (loopdb 11 §2), chỉ muộn hơn. Follower đến trong lúc leader ngủ thấy `syncing` và chờ như bình thường.
- **`commit_delays`** trong `Stats` đếm số lần leader đã chờ, để thấy nút có tác dụng hay không (cột "fsync có chờ" ở bảng dưới).

Test trong [group_commit.rs](../../loopdb/tests/group_commit.rs), dùng `Gate` có sẵn để giữ fsync "đang chạy", nên thứ tự xen kẽ được ép xảy ra:
- `commit_delay_lets_a_transaction_about_to_commit_join_the_group`: `a` fsync một mình, `b` append trong lúc đó, `c` đang mở giao dịch khi fsync của `a` xong. Có `commit_delay` thì leader của `b` chờ, `c` append vào cùng nhóm: **3 commit, 2 fsync, 1 lần chờ**. Không có độ trễ: 3 fsync, 0 lần chờ. `commit_siblings = 2` với chỉ một giao dịch khác đang mở: không chờ.
- `a_lone_writer_never_waits_for_commit_delay`: với `commit_delay = 2 s` và `commit_siblings = 1`, ba commit liên tiếp của một client xong trong dưới 2 giây, và không lần nào chờ. Một giao dịch bị bỏ (drop không commit) không còn được đếm là đang mở. `commit_siblings = 0` thì chờ cả khi một mình (3 lần chờ, ≥ 6 giây): nút thật sự có tác dụng.

### 11.2. Kết quả

[groupcommit.sh](../../kernel/ebpf/test/groupcommit.sh) với `DELAYS="0 1000 2000 4000"` (µs), `commit_siblings = 5`, đĩa virtio, 5 lượt × 5 giây. Đo ngày 2027-01-02, cùng máy như §10.

**Bài học về cách đo trước.** Lần chạy đầu đo từng độ trễ liền một mạch (mọi lượt của độ trễ 0, rồi mọi lượt của 1.000, ...). fsync của máy host nhanh dần trong lúc đó, từ 12,5 xuống 7,1 ms. Ở 1 thread, nơi không bao giờ chờ (`commit_siblings`), "độ trễ 1.000 µs" trông nhanh hơn 74%, mà thật ra chỉ là đĩa đã nhanh hơn. Script giờ để lượt lặp ở vòng ngoài cùng, nên mỗi lượt chạy đủ mọi độ trễ ngay cạnh nhau, và mọi cấu hình chịu cùng một độ trôi. Bảng dưới là lần đo xen kẽ đó. Số là trung vị, trong ngoặc là thấp nhất đến cao nhất.

| thread | commit_delay | commit/s | p50 | p99 | commit/fsync | fsync có chờ | fdatasync trung bình |
|---|---|---|---|---|---|---|---|
| 1 | 0 | 131 (82–132) | 7,99 ms | 11,2 ms | 1,00 | 0% | 7,16 ms |
| 1 | 1 ms | 129 (79–138) | 8,12 ms | 10,7 ms | 1,00 | 0% | 7,24 ms |
| 1 | 4 ms | 122 (79–138) | 8,39 ms | 10,7 ms | 1,00 | 0% | 7,64 ms |
| 8 | 0 | 564 (328–640) | 13,5 ms | 23,1 ms | 4,00 | 0% | 6,56 ms |
| 8 | 1 ms | **654** (381–707) | **10,0 ms** | 23,7 ms | 5,65 | 100% | 6,83 ms |
| 8 | 2 ms | 648 (394–688) | 10,3 ms | 27,6 ms | 6,73 | 100% | 7,39 ms |
| 8 | 4 ms | 575 (471–611) | 13,1 ms | 32,0 ms | 7,85 | 99% | 8,03 ms |
| 64 | 0 | 3.448 (2.627–3.716) | 14,7 ms | 62,7 ms | 26,1 | 0% | 5,70 ms |
| 64 | 1 ms | 3.656 (3.353–3.749) | 15,4 ms | 61,7 ms | 31,6 | 100% | 5,49 ms |
| 64 | 2 ms | 3.508 (3.452–3.578) | 17,0 ms | 65,1 ms | 35,3 | 100% | 5,67 ms |
| 64 | 4 ms | 3.338 (3.319–3.359) | 14,6 ms | 68,3 ms | 41,4 | 100% | 5,82 ms |

Số `fdatasync` fsynclat thấy vẫn bằng đúng `commit_fsyncs` ở mọi lượt.

Một lần đo trước đó trên RAM disk (không xen kẽ, 3 lượt), với `commit_delay = 2 ms`: ở 8 thread, commit/fsync lên 7,34 nhưng throughput **giảm** từ 3.477 xuống 2.447 commit/s (−30%). Ở 64 thread thì không đổi (3.525 và 3.512).

### 11.3. Đọc kết quả

- **Một client không bị ảnh hưởng.** Không lần nào chờ (`commit_siblings`). Chênh lệch giữa các hàng 1 thread (131 → 122) nằm trong khoảng dao động của chính chúng.
- **8 thread, 1 ms: +16% throughput, p50 giảm 26%** (13,5 → 10,0 ms). Nhóm to lên (4,0 → 5,65 commit/fsync). Độ trễ giảm vì mỗi commit không còn chờ trọn hai fsync (hai nhóm thay phiên, §10.3). Phần lớn thời gian nó chờ một fsync cộng 1 ms.
- **Chờ lâu hơn thì nhóm to hơn nhưng chậm hơn.** 4 ms cho gần đủ 8 commit mỗi fsync (7,85), nhưng mỗi vòng dài thêm 4 ms, nên throughput về lại mức không chờ và p99 xấu hơn. Điểm tốt nhất là khoảng 1 ms, tức cỡ 15% thời gian fsync: vừa đủ để vài giao dịch vừa được ACK kịp append.
- **64 thread: chỉ +6%.** Nhóm đã to sẵn (26 commit/fsync). Nút cổ chai là phần append tuần tự dưới slot ghi duy nhất, nhất là dưới KASAN, chứ không phải số fsync.
- **Khi fsync rẻ, chờ là lỗ.** Trên RAM disk (fsync 0,14 ms), chờ 2 ms để tiết kiệm fsync giống như bỏ tiền mua cái đang được cho không: −30% ở 8 thread.

Vậy `commit_delay` chỉ có lợi trong một khoảng hẹp: nhiều writer đồng thời, fsync đắt, và độ trễ nhỏ so với fsync. Tài liệu PostgreSQL (phần cấu hình WAL) khuyên bắt đầu thử từ khoảng một nửa thời gian flush trung bình mà `pg_test_fsync` báo. Ở đây một nửa (~4 ms) đã là quá nhiều. Đó là vì tải ở đây là vòng kín: thread được ACK sẽ commit lại ngay, nên không cần chờ lâu. Tải vòng mở (client đến ngẫu nhiên) có thể khác. Vì vậy loopdb giữ mặc định là 0.

## 12. Đo qua `loopdb-server` với nhiều kết nối

§10 và §11 đo engine ngay trong một tiến trình (`loopdb-bench` gọi `begin_write`/`commit` trực tiếp). Client thật thì đi qua giao thức PostgreSQL, TCP, parser và planner. Câu hỏi của bài tập 4: phần đó thêm bao nhiêu vào mỗi commit, và nó làm nhóm to lên hay nhỏ đi?

### 12.1. Cách đo

[loopdb-pgbench](../../loopdb/src/bin/loopdb-pgbench.rs) là một client giao thức PostgreSQL tự viết, không phụ thuộc thư viện nào. Mỗi kết nối chèn một dòng mỗi vòng lặp, theo một trong ba kiểu:

| kiểu | gửi gì | số round trip |
|---|---|---|
| `autocommit` | `INSERT ...` (giao dịch ngầm của server) | 1 |
| `batch` | `BEGIN; INSERT ...; COMMIT` trong một message | 1 |
| `txn` | `BEGIN`, `INSERT ...`, `COMMIT`: ba message riêng | 3 |

id lấy từ một bộ đếm toàn cục, bắt đầu từ `giây unix << 24`, nên các lượt không đụng khóa chính của nhau. Lỗi (ví dụ `Busy` khi chờ slot ghi quá 5 giây) được đếm chứ không thử lại. Độ trễ tính từ lúc gửi message đầu đến `ReadyForQuery` của COMMIT.

`BENCH=server` trong [groupcommit.sh](../../kernel/ebpf/test/groupcommit.sh) làm như sau:
- build thêm `loopdb-server` và `loopdb-pgbench` (static);
- bật loopback (`ifconfig lo 127.0.0.1 up`; busybox có applet này);
- mỗi lượt đo dựng một server mới trên thư mục trống, chạy `--setup` (tạo bảng, ngoài vùng fsynclat đo), rồi fsynclat bọc quanh `loopdb-pgbench`, xong thì tắt server.

Kiểu `engine` chạy `loopdb-bench` **trong cùng vòng lặp**. Vì vậy mốc so sánh chịu cùng độ trôi của đĩa host (bài học ở §11.2). Thứ tự vòng lặp: lượt → FS → kiểu → kết nối → `commit_delay`. 4 lượt × 5 giây, `commit_siblings = 5`, đo ngày 2027-01-02. fsync của host lần này khoảng 10–11 ms. Số là trung vị, trong ngoặc là thấp nhất đến cao nhất. Cả 192 lượt không có lỗi nào. Ở 48 lượt `engine`, số `fdatasync` vẫn khớp `commit_fsyncs`.

### 12.2. Kết quả: đĩa virtio (fsync ~10,5 ms)

| conn | kiểu | commit/s | p50 | p99 | commit/fsync | commit/s với `commit_delay` 1 ms |
|---|---|---|---|---|---|---|
| 1 | engine | 90 (54–98) | 10,5 ms | 17,9 ms | 1,00 | 86 |
| 1 | autocommit | 73 (48–135) | 11,8 ms | 24,1 ms | 1,00 | 86 |
| 1 | batch | 86 (79–144) | 11,1 ms | 16,8 ms | 1,00 | 87 |
| 1 | txn | 84 (77–128) | 11,4 ms | 18,0 ms | 1,00 | 79 |
| 8 | engine | 336 (208–389) | 22,8 ms | 38,7 ms | 3,99 | **385** (5,45/fsync) |
| 8 | autocommit | 346 (192–573) | 22,3 ms | 37,5 ms | 4,00 | **390** (4,76/fsync) |
| 8 | batch | 371 (349–559) | 20,6 ms | 34,0 ms | 3,99 | 394 (4,78/fsync) |
| 8 | txn | 370 (319–554) | 20,5 ms | 42,2 ms | 3,98 | 367 (4,21/fsync) |
| 64 | engine | 2.073 (1.350–2.816) | 23,5 ms | 136 ms | 29,0 | 2.142 |
| 64 | autocommit | 2.226 (1.361–2.882) | 24,4 ms | 90,7 ms | 29,9 | 2.365 |
| 64 | batch | 2.269 (2.012–2.710) | 22,7 ms | 90,3 ms | 28,9 | 2.218 |
| 64 | txn | **1.226** (1.083–1.414) | **46,3 ms** | 139 ms | **12,8** | 1.256 (14,1/fsync) |

### 12.3. Kết quả: RAM disk (fsync ~0,15 ms)

| conn | kiểu | commit/s | p50 | p99 | commit/s với 1 ms |
|---|---|---|---|---|---|
| 1 | engine | 2.957 | 0,24 ms | 1,48 ms | 2.862 |
| 1 | autocommit | 1.393 | 0,62 ms | 1,87 ms | 1.395 |
| 1 | batch | 1.274 | 0,67 ms | 2,02 ms | 1.249 |
| 1 | txn | 659 | 1,30 ms | 4,00 ms | 738 |
| 8 | engine | 3.354 | 2,06 ms | 8,58 ms | 3.131 (−7%) |
| 8 | autocommit | 3.400 | 2,04 ms | 9,21 ms | 3.090 (−9%) |
| 8 | batch | 3.057 | 2,21 ms | 11,1 ms | 2.804 (−8%) |
| 8 | txn | 1.565 | 4,74 ms | 17,2 ms | 1.260 (−19%) |
| 64 | engine | 3.388 | 16,4 ms | 58,9 ms | 3.260 |
| 64 | autocommit | 2.938 | 17,2 ms | 99,5 ms | 2.664 (−9%) |
| 64 | batch | 2.886 | 18,8 ms | 94,1 ms | 2.704 (−6%) |
| 64 | txn | 1.416 | 40,2 ms | 149 ms | 1.267 (−11%) |

Không có độ trễ thì RAM disk gần như không gom được gì (1,00–1,07 commit/fsync): fsync xong trước khi commit kế tiếp kịp append.

### 12.4. Đọc kết quả

- **Trên đĩa thật, SQL và TCP gần như không tốn gì.** Ở 1, 8 và 64 kết nối, `autocommit` và `batch` nằm trong khoảng dao động của `engine`. Nhóm cũng to y như vậy (4,0 và ~29 commit mỗi fsync). Lý do là phần server thêm vào chỉ cỡ 0,4 ms (xem dòng dưới), so với 10 ms của một fsync. Khi fsync áp đảo thì thứ cần tối ưu là số fsync, không phải parser.
- **RAM disk cho thấy cái giá thật: khoảng 0,4 ms mỗi commit.** Với 1 kết nối, p50 đi từ 0,24 ms (engine) lên 0,62 ms (autocommit), tức throughput giảm một nửa. 0,4 ms đó gồm hai lần đi qua loopback, parse, plan và chạy INSERT, tất cả trong kernel debug có KASAN. Từ 8 kết nối trở lên thì phần này chạy song song giữa các kết nối (chỉ đoạn append cần slot ghi), nên server lại ngang engine (3.400 so với 3.354).
- **`txn` ở 64 kết nối: một nửa throughput, một nửa kích thước nhóm, mà không phụ thuộc đĩa.** Session lấy slot ghi khi gặp câu ghi đầu tiên (`INSERT`, xem `session.rs`), và chỉ nhả khi COMMIT đến. Giữa hai lúc đó là một round trip: server trả kết quả INSERT, client nhận, rồi mới gửi COMMIT. Với 64 client và 64 thread server trên 4 vCPU, round trip đó còn gồm cả thời gian chờ được lập lịch. Slot ghi là tuần tự, nên throughput bị chặn ở `1 / thời gian giữ slot`. Số đo khớp mô hình này:
  - virtio 1.226 commit/s, RAM disk 1.416: gần bằng nhau dù fsync chênh nhau 70 lần. Vậy nút cổ chai không phải là đĩa;
  - 1 / 1.250 ≈ 0,8 ms giữ slot mỗi giao dịch. Trong một fsync 10 ms chỉ có ~12 giao dịch kịp đi qua slot, và nhóm đo được đúng là 12,8 (so với 29,9 của `autocommit`).

  `batch` gửi cùng ba câu lệnh trong một message, nên slot không bao giờ phải chờ mạng, và nó ngang `autocommit`. Đây chính là lý do PostgreSQL khuyên giữ giao dịch ngắn, và pgbench có `-M prepared` và pipeline mode: giữ khóa qua một round trip mạng thì tốn hơn cả fsync.
- **`commit_delay` qua server: lợi ít hơn, chỉ ở cùng một vùng.** Virtio, 8 kết nối, 1 ms: engine +15%, autocommit +13%, batch +6%, txn −1%. Nhóm to lên ít hơn so với engine (4,76 so với 5,45 commit mỗi fsync). Một giao dịch vừa được ACK phải đi một vòng mạng trước khi append lại, nên 1 ms chờ đón được ít người hơn. Với `txn`, nút cổ chai là slot chứ không phải số fsync, nên chờ chẳng giúp gì. Trên RAM disk thì chờ luôn là lỗ (−6% đến −19%), như §11.
- **Không lần nào `Busy`.** Ngay cả `txn` với 64 kết nối xếp hàng chờ slot, thời gian chờ vẫn dưới mức `writer_wait` 5 giây.

**Giới hạn của phép đo.** Client và server chạy cùng máy ảo, tranh nhau 4 vCPU, và kernel là bản debug (KASAN, lockdep). Nên 0,4 ms là cận trên của chi phí SQL+TCP, và con số cho `txn` phụ thuộc vào cách lập lịch. Khoảng dao động lớn (ví dụ 192–573 commit/s) là do đĩa host, nên chỉ nên so trung vị của các cấu hình đo xen kẽ nhau.

## 13. Pipeline: không giữ slot ghi qua mạng

§12.4 cho thấy `txn` mất một nửa throughput vì slot ghi bị giữ qua một round trip. Ý đầu tiên là cho server "đọc trước" message kế tiếp. Nhưng với client `txn` thì không có gì để đọc trước: client chờ câu trả lời của `INSERT` rồi mới gửi `COMMIT`. Nên trong lúc server giữ slot, `COMMIT` chưa hề có trong socket. Không thay đổi nào ở server giúp được client đó, trừ khi đổi ngữ nghĩa, ví dụ chạy `INSERT` mà không lấy slot rồi kiểm xung đột lúc `COMMIT` (concurrency lạc quan, xem bài tập 6).

Thứ giúp được là **client không chờ**: gửi `BEGIN`, `INSERT`, `COMMIT` thành ba message trong một `write`, như pipeline mode của libpq. Khi server chạy `INSERT` thì `COMMIT` đã nằm trong `BufReader`, nên slot không còn phải chờ mạng.

Phía server, việc còn lại là trả lời cho gọn. Trước đây `ready()` luôn flush, nên một pipeline ba câu lệnh tốn ba lần `send()`. Giờ nó bỏ qua flush nếu **trọn một message kế tiếp** đã nằm trong bộ đệm đọc ([loopdb 08 §6.3](../loopdb/08-pg-wire-protocol.md)), và cả ba câu trả lời đi chung một lần `send()`. Điều kiện phải là "trọn một message": chỉ khi đó lần đọc kế tiếp mới chắc chắn không chặn, nên không có câu trả lời nào bị kẹt lại trong lúc thread ngủ trong `recv()`. Test `a_reply_is_not_held_for_a_half_sent_message` cắt message thứ hai giữa chừng. Nới điều kiện thành "bộ đệm còn byte" thì nó treo.

`loopdb-pgbench --mode pipeline` gửi đúng pipeline đó.

### 13.1. Số syscall

Đếm bằng `strace -f -e trace=sendto,pwrite64` trên WSL (Linux 6.6), 8 kết nối, 2 giây. Rust gửi trên socket bằng `sendto`, nên `syscw` trong `/proc/<pid>/io` (chỉ đếm `write`/`pwrite`) không thấy chúng.

| server | kiểu | `sendto` / giao dịch | `pwrite64` / giao dịch |
|---|---|---|---|
| trước (`f230fa5`) | txn | 3,01 | 1,02 |
| trước | pipeline | **3,01** | 1,02 |
| trước | batch | 1,00 | 1,02 |
| sau | txn | 3,01 | 1,02 |
| sau | pipeline | **1,00** | 1,02 |
| sau | batch | 1,00 | 1,02 |

`pwrite64` là một lần append WAL mỗi commit, không đổi.

### 13.2. Throughput trong QEMU

[groupcommit.sh](../../kernel/ebpf/test/groupcommit.sh) với `BENCH=server MODES="txn pipeline batch"`, 4 lượt × 5 giây, xen kẽ như §12. fsync của host lần này khoảng 7 ms. Không lỗi nào ở cả 72 lượt.

| FS | conn | txn | pipeline | batch | commit/fsync (txn / pipeline) |
|---|---|---|---|---|---|
| virtio | 1 | 114 | 124 | 123 | 1,00 / 1,00 |
| virtio | 8 | 387 (p50 17,8 ms) | 530 (13,8 ms) | 532 (14,0 ms) | 3,96 / 3,99 |
| virtio | 64 | 1.132 (p50 50,9 ms) | **2.258** (22,5 ms) | 2.715 (19,3 ms) | **8,79 / 25,2** |
| RAM disk | 1 | 562 | **1.186** | 1.186 | 1 / 1 |
| RAM disk | 8 | 1.500 | 2.784 | 2.954 | 1 / 1,06 |
| RAM disk | 64 | 1.432 | 2.922 | 2.730 | 1 / 1,06 |

### 13.3. Đọc kết quả

- **Pipeline ngang `batch`.** Hai kiểu chạy cùng ba câu lệnh, cùng một round trip, và cùng một `send()` mỗi giao dịch. Chênh lệch giữa chúng (ví dụ 2.258 so với 2.715 ở virtio, 64 kết nối) nằm trong khoảng dao động (2.011–2.910 so với 2.010–2.948).
- **Gấp đôi `txn` ở 64 kết nối, và nhóm lại to như `autocommit`** (25 so với 8,8 commit mỗi fsync). Slot ghi không còn bị giữ qua mạng, nên trong một fsync có đủ giao dịch đi qua slot.
- **1 kết nối trên RAM disk: gấp đôi.** Ba round trip còn một, nên độ trễ p50 giảm từ 1,54 xuống 0,71 ms.
- **Phần nào là của server?** Lợi về throughput phần lớn đến từ việc client không chờ. Server cũ cũng chạy được pipeline, vì nó đã đọc qua `BufReader`, chỉ là tốn ba lần `send()`. Thay đổi ở server cắt hai phần ba số `sendto` (§13.1), và làm pipeline nhiều câu lệnh tốn đúng bằng `batch`. Throughput trong QEMU chỉ đo với server mới. Nên đừng gán mức gấp đôi cho thay đổi ở server.

Bài học: thứ làm `txn` chậm là **client chờ trong lúc giữ khóa**. Server chỉ làm cho việc không chờ bớt tốn kém. Đây là lý do driver hiện đại có pipeline (libpq 14, JDBC batch, `asyncpg`), và PostgreSQL khuyên dồn giao dịch ngắn vào một round trip.

## 14. Giao dịch lạc quan: sửa `txn` ở server

§13 sửa `txn` ở client (pipeline). [loopdb 26](../loopdb/26-optimistic-transactions.md) sửa ở server, với `loopdb-server --optimistic-txn`. Câu ghi đầu tiên không lấy slot, mà ghi trang riêng trên snapshot. Session ghi lại từng câu lệnh cùng digest của kết quả client đã thấy. COMMIT mới lấy slot: nếu có ai commit trước thì chạy lại các câu lệnh trên trạng thái mới nhất, và chỉ commit khi mọi kết quả giống hệt, nếu không thì trả `40001`.

Cùng client `txn` như §12, 64 kết nối, fsync của host ~6,5 ms:

| | txn | txn-opt | pipeline | commit/fsync (txn / txn-opt) |
|---|---|---|---|---|
| virtio | 1.358 | **2.558** | 3.160 | 9,1 / 24,8 |
| RAM disk | 1.628 | **3.272** | 3.593 | 1,00 / 1,22 |

Lần đo đầu cho kết quả ngược lại: 237 commit/s, và p99 3,4 giây. Thủ phạm là một lỗi checkpoint có từ trước: khi WAL không reset được vì còn snapshot cũ, **mọi** commit sau đó checkpoint lại, và chờ hai fsync trong lúc giữ slot. Sửa lỗi đó xong thì lộ lỗi thứ hai: WAL dài 100 MiB sau 5 giây, vì các giao dịch lạc quan chồng nhau không bao giờ để WAL reset. Cả hai được sửa ở loopdb 26 §2.1. WAL giờ nằm ở 3–5 MiB.

Với `UPDATE` một tài khoản ngẫu nhiên (`--mode update`, giao dịch TPC-B của pgbench), 64 kết nối: 803 → 1.763 commit/s trên virtio. 93% commit được nhận nhờ kiểm theo trang, không cần chạy lại ([loopdb 26 §5.1](../loopdb/26-optimistic-transactions.md)). Riêng phần kiểm theo trang chỉ thêm 4–11%, vì chạy lại một câu lệnh đã rẻ.

Đo thời gian giữ slot cho thấy chạy lại chỉ chiếm 2,5–7%, còn ghi WAL chiếm 53–79%, chủ yếu là CRC32 trên trang 8 KiB. Vì vậy bước tiếp theo không phải kiểm theo dòng. Thay vào đó, CRC32 đổi sang slicing-by-8, và trang được băm trước khi lấy slot ([loopdb 26 §5.2](../loopdb/26-optimistic-transactions.md)). Sau đó thêm CRC bằng PCLMULQDQ (nhanh 20 lần). Số A/B công bố lần đầu cho hai bước này (+40% rồi +2–5%) là sai, vì bản build bị dùng lại (§15.5). Đo lại sạch thì cả hai đều nằm trong mức nhiễu: `update-opt` trên RAM disk 2.904 → 3.323 → 3.384 commit/s, virtio không đổi. Phần còn lại trong slot là chính `pwrite`, ~100 µs mỗi lần (bài tập 7, §15).

## 15. Độ trễ `pwrite`: vì sao ghi WAL chậm

[loopdb 26 §5.3](../loopdb/26-optimistic-transactions.md) để lại một câu hỏi. CRC đã nhanh 20 lần, nhưng phần lớn thời gian giữ slot vẫn là một `pwrite` 8–24 KiB vào WAL: ~130 µs trên RAM disk, ~90 µs trên virtio. Giả thuyết lúc đó là `pwrite` bị chặn bởi fsync đang chạy trên cùng file.

### 15.1. `fsynclat -w`

fsynclat có thêm hai chương trình trên `sys_enter_pwrite64`/`sys_exit_pwrite64` (bật bằng `-w`, hay `fl_config.pwrite`). Histogram của `pwrite` được tách làm đôi:

- `pwrite`: trong suốt lúc nó chạy, không có fsync/fdatasync nào của tiến trình được theo dõi đang chạy;
- `pwrite_during_sync`: có một sync **đang chạy** lúc nó bắt đầu, hoặc một sync **bắt đầu** trước khi nó xong.

Để biết điều đó, có một map mới, `fl_sync`: một `ARRAY` dùng chung cho mọi CPU (không phải per-CPU), giữ hai số, "sync đang chạy" và "sync đã bắt đầu". Chương trình enter của sync cộng 1 vào cả hai, exit trừ 1 ở số thứ nhất. Các phép cộng này là lệnh `BPF_ATOMIC | BPF_ADD` (nguyên tử, vì nhiều CPU cùng sửa một giá trị; `stats` không cần vì nó per-CPU). Enter của `pwrite` đọc cả hai số và lưu số "đã bắt đầu" vào entry của nó trong `start` (giá trị giờ 24 byte). Exit so sánh lại: số đó thay đổi tức là có sync bắt đầu trong lúc `pwrite` chạy.

Hai chi tiết:
- Chỉ đếm sync đã được ghi vào `start`. Sync không được theo dõi (map đầy) cũng không được cộng, nên exit của nó (không tìm thấy entry) không trừ. Nếu cộng mà không trừ, số "đang chạy" lệch mãi.
- Exit được gắn trước enter, như trước. Một sync bắt đầu trước lúc gắn thì không có entry, nên không được cộng và không bị trừ.

### 15.2. Kiểm chứng

Ba test mới trong [fsynclat_test.c](../../kernel/ebpf/test/fsynclat_test.c), chạy với cả JIT và trình thông dịch:

- `pwrite_alone_is_not_during_a_sync`: một thread, `pwrite` và sync xen kẽ, nên không `pwrite` nào chồng lên sync: đúng 80 `pwrite` trong `pwrite`, 0 trong `pwrite_during_sync`. Số sync đang chạy về 0, đã bắt đầu đúng 80. Một tracer không bật `-w` cùng lúc vẫn thấy các sync như trước.
- `pwrite_during_a_sync`: một thread `pwrite` 3.000 lần, một thread khác fdatasync liên tục. Mỗi `pwrite` được đếm đúng một lần, trong một trong hai histogram, và có ít nhất một lần chồng nhau (thử lại đến 10 lượt, vì việc chồng nhau tùy bộ lập lịch). Số sync đã bắt đầu bằng `syscfs` của `task_io_stat` (K2).
- `a_sync_begun_during_a_pwrite`: một `pwrite` bị **giữ lại trong kernel** bằng `userfaultfd`. Trang nguồn của nó chưa có, nên việc chép từ user space chặn cho tới khi test cấp trang (`UFFDIO_COPY`). Trong lúc đó một fsync chạy trọn vẹn, từ đầu tới cuối. `pwrite` đó phải được tính là chồng lên sync, dù lúc nó bắt đầu và lúc nó xong đều không có sync nào đang chạy. Kernel test giờ bật `CONFIG_USERFAULTFD`.

Mutation, mỗi mutant một lần chạy QEMU. 5/6 bị giết: không trừ khi sync xong, không đếm sync đã bắt đầu, đọc sai offset của entry, đếm cả sync không được theo dõi, và exit của `pwrite` bỏ qua số đã bắt đầu (chỉ test `userfaultfd` giết được mutant này). Lần đầu có ba mutant "bị giết" giả: thay lệnh nhảy có điều kiện bằng `JA` làm một đoạn code thành không tới được, và verifier từ chối chương trình (`EINVAL`) trước khi test nào chạy. Bản đúng dùng lệnh nhảy có điều kiện luôn đúng.

Mutant còn sống: enter của `pwrite` bỏ qua "sync đang chạy". Muốn giết nó, phải giữ một fsync ở giữa hai tracepoint lâu tùy ý. Fsync không đọc bộ nhớ user nên `userfaultfd` không giữ được nó. Ý định ban đầu là để một `pwrite` bị giữ trên cùng file giữ khóa inode, làm fsync phải chờ. Đọc mã nguồn 6.12 thì thấy fsync của ext2 (`generic_buffers_fsync_noflush`, "for simple filesystems with no inode lock") **không lấy khóa inode**. Vậy giả thuyết ở loopdb 26 §5.3 về ext2 là sai, và đọc mã nguồn trước khi đo đã cho biết điều đó.

### 15.3. Đo loopdb

`loopdb-server`, 64 kết nối, `PWRITE=1` (groupcommit.sh chạy `fsynclat -w`). Số là độ trễ trung bình của `pwrite`, và số lần gọi:

| FS | kiểu | `pwrite` | `pwrite_during_sync` |
|---|---|---|---|
| virtio (ext4) | `update-opt` | 10,9 µs (5.484) | 85,6 µs (10.433) |
| virtio | `txn-opt` | 46,7 µs (430) | 92,7 µs (10.748) |
| RAM disk (ext2) | `update-opt` | 51,0 µs (16.364) | 122,6 µs (12.754) |
| RAM disk | `txn` (một writer) | 114,6 µs (9.938) | 112,9 µs (456) |

Nhìn virtio thì tưởng xác nhận giả thuyết: chồng lên sync thì chậm gấp 8. Nhưng dòng cuối bác bỏ nó. Với `txn` trên RAM disk, hầu như không `pwrite` nào chồng lên sync, mà vẫn tốn 115 µs, và histogram hẹp: 75% nằm trong 65–131 µs. Vậy là chính lệnh `pwrite` chậm. Số liệu loopdb cũng bị nhiễu: trên virtio, fsync ~10 ms gần như lúc nào cũng đang chạy, nên mọi lần ghi WAL đều rơi vào `pwrite_during_sync`, còn `pwrite` "một mình" phần lớn là checkpoint **ghi đè** trang của file database.

### 15.4. Một bài đo có kiểm soát: `pwbench`

[pwbench.c](../../kernel/ebpf/test/pwbench.c) ghi các bản ghi 8.216 byte nối nhau (đúng một frame WAL, không thẳng hàng với trang 4 KiB), đo trong user space, theo hai biến:

- `append`: file lớn dần, về rỗng (`ftruncate`) mỗi 64 MiB, như `Wal::reset`. Mỗi bản ghi cần block mới.
- `overwrite`: cùng 64 MiB đó, ghi trước một lần rồi fdatasync, sau đó ghi đè vòng quanh. Không cấp phát block nào.
- Có hay không một thread fdatasync liên tục trên một file descriptor khác của cùng file, như `Inner::wal_sync`.

`BENCH=pwrite`, 2 lượt × 4 giây, trung bình (µs):

| | append | append + sync | **overwrite** | **overwrite + sync** |
|---|---|---|---|---|
| RAM disk (ext2) | 82,8–85,1 | 88,1–89,5 | **7,6–7,7** | **8,5–9,0** |
| virtio (ext4) | 31,5–51,1 | 37,1–52,3 | **7,1–7,6** | **8,7–9,1** |

fsynclat và `pwbench` đồng ý với nhau (84,0 so với 85,1 µs, ...). Kết luận:

- **Cái đắt là làm file lớn ra, không phải fsync chạy song song.** Ghi đè nhanh hơn 10 lần trên ext2 và 4–6 lần trên ext4. Có sync song song chỉ thêm 3–20%.
- ext2 cấp phát block ngay trong `write` (`ext2_get_block` với `create`, tìm trong bitmap). ext4 hoãn cấp phát tới lúc writeback (delalloc), nhưng vẫn phải giữ chỗ và cập nhật kích thước file và inode trong một handle journal, nên vẫn chậm hơn ghi đè 4 lần.
- Cả hai đều đo trên **kernel debug** (KASAN, lockdep, kmemleak), nên số tuyệt đối bị thổi phồng. Chỉ nên tin tỷ lệ.

Vì vậy `Wal::reset` là chỗ cần sửa: nó cắt WAL về 0 byte (`set_len(0)`), nên thế hệ WAL sau lại phải cấp phát mọi block. SQLite không cắt. Nó giữ file, ghi header với salt mới, rồi ghi đè frame cũ từ đầu. Frame còn sót của thế hệ trước mang salt cũ nên bị bỏ qua khi phục hồi (loopdb cũng kiểm salt ở `check_frame`). Cắt file chỉ xảy ra khi WAL vượt quá `journal_size_limit`. Đó là bước tiếp theo, và nó đụng tới phục hồi sau crash, nên cần test power-loss riêng.

### 15.5. Sửa: reset WAL giữ file

[loopdb 03 §5.1](../loopdb/03-wal-and-recovery.md) làm như SQLite. Reset ghi header với salt mới, fsync header, và để thế hệ sau ghi đè lên frame cũ. File chỉ bị cắt khi dài hơn `wal_size_limit` (mặc định 64 MiB). `pwbench` có thêm chế độ thứ ba, fdatasync ngay sau mỗi bản ghi trên cùng thread (`SYNC=2`, như một writer duy nhất không có group commit). Trung bình `pwrite` (µs):

| | append | append + sync thread | append + sync ngay sau | overwrite | overwrite + sync thread | overwrite + sync ngay sau |
|---|---|---|---|---|---|---|
| RAM disk (ext2) | 82,8–85 | 88–90 | 91,8 | 7,3–7,7 | 8,5–9,4 | 15,5 (p50 8,4) |
| virtio (ext4) | 31–51 | 34–52 | 279 | 7,1–8,2 | 8,7–9,9 | 213,8 |

Cột cuối trên virtio chưa giải thích được: `pwrite` ghi đè ngay sau một `fdatasync` tốn ~214 µs, gấp 30 lần khi không có sync. Bản ghi dài 8.216 byte, nên bản ghi sau luôn dùng chung một trang 4 KiB với bản ghi vừa được sync. Đó là manh mối đầu tiên, nhưng hóa ra là manh mối sai (§15.6).

Đo lại loopdb với `fsynclat -w`, so với `5230aeb`:

| | trước (cắt WAL) | **sau (giữ file)** |
|---|---|---|
| engine, RAM disk, 1 thread | 3.133–3.801 commit/s, `pwrite` 101–121 µs, `fdatasync` 125–154 µs | **9.755–9.956** commit/s, `pwrite` **14,5–15,6 µs**, `fdatasync` 72–74 µs |
| engine, virtio, 64 thread | 1.490–1.535 commit/s, `fdatasync` ~17–18 ms | **4.279–4.463** commit/s, `fdatasync` **4,5–4,6 ms**, `pwrite` 19–24 µs |
| server, RAM disk, `update-opt` 64 kết nối | 2.892 | **5.036** |
| server, virtio, `update-opt` 64 kết nối | 1.201, `fdatasync` 21 ms | **3.126**, `fdatasync` 5,1 ms |

Trên RAM disk, kết quả đúng như §15.4 dự đoán: `pwrite` nhanh gấp 7 lần. Trên virtio có một điều §15.4 không đo: **`fdatasync` nhanh gấp 4 lần**. Khi file lớn ra, `fdatasync` phải commit journal của ext4, vì kích thước file và bản đồ block là metadata cần để đọc lại dữ liệu. Khi chỉ ghi đè, những thứ đó không đổi, và `fdatasync` chỉ cần ghi dữ liệu rồi flush cache của đĩa. fdatasync nhanh hơn thì mỗi nhóm commit xong sớm hơn, và đó là phần lớn mức tăng ×2,6.

**Số lần chạy ít, và phải tin tỷ lệ chứ không tin từng số.** Nhiễu giữa các lần chạy nối tiếp nhau khoảng ±30%: `78b6624` và `5230aeb` có code loopdb y hệt, mà `txn-opt` trên RAM disk cho 3.734 và 2.602.

**Bài học: bản build bị dùng lại.** Lần đo đầu của thay đổi này cho thấy bản "mới" vẫn cắt WAL (`wal bytes 2160840, resets 20`). Script A/B (`groupcommit.sh` qua một wrapper) giải nén cây nguồn của các bản vào cùng một thư mục build, và `tar` giữ mtime gốc của file. Cargo chỉ build lại khi mtime của nguồn mới hơn output. Vì vậy một bản có thể chạy binary của bản trước mà không có cảnh báo nào. Lỗi này làm sai các A/B đã công bố cho loopdb 26 §5.2 và §5.3. Giờ mỗi bản có thư mục riêng, giải nén bằng `tar -m` (mtime = lúc giải nén), và in sha256 của `loopdb-server` và `loopdb-bench` trước khi đo. Bảy bản build trong lần đo lại có bảy sha256 khác nhau.

### 15.6. `pwrite` ngay sau `fdatasync`: lỗi không nằm ở ext4

Bài tập 8. Có ba giả thuyết, mỗi giả thuyết có một phép đối chứng trong [pwbench.c](../../kernel/ebpf/test/pwbench.c):

| giả thuyết | đối chứng | kết quả |
|---|---|---|
| H1: bản ghi sau dùng chung trang 4 KiB với bản ghi vừa sync, nên phải chờ writeback | bản ghi 8.192 byte, thẳng hàng theo trang (`RECORD`) | **sai**: vẫn chậm y như vậy |
| H2: `fdatasync` ngủ chờ I/O, và thread thức dậy với CPU "nguội" | không sync, chỉ **ngủ** 2 ms (`SYNC=3`) | **đúng**: chậm bằng sau `fdatasync` |
| H3: thời gian trôi làm mtime đổi, nên mỗi lần ghi cần một handle journal (`ext4_dirty_inode`) | không ngủ, **quay** 2 ms (`SYNC=4`), rồi mount `lazytime` | **sai**: quay cũng chậm, nhưng `lazytime` không đổi gì |

H1 lẽ ra loại được ngay từ mã nguồn. `write_begin` chỉ chờ writeback của trang (`folio_wait_stable`) khi thiết bị yêu cầu "stable writes", và virtio-blk không yêu cầu. Hơn nữa `fdatasync` đã chờ writeback xong rồi mới trả về. H3 cũng có cơ sở: với HZ=1000 thì mtime đổi mỗi 1 ms. Trong 6.12, `lazytime` đổi `I_DIRTY_SYNC` thành `I_DIRTY_TIME`, và `__mark_inode_dirty` không gọi `->dirty_inode` cho `I_DIRTY_TIME`. Nhưng đo thì H3 không giải thích được gì.

Phép đối chứng quyết định là **`memcpy`** (`MODE=memcpy`): chép 8.216 byte vào một buffer 64 MiB, cùng các offset, **không có system call nào**. Trên virtio, p50 tính bằng µs, 2 lượt × 4 giây:

| sau mỗi thao tác | `memcpy` 8 KiB | `pwrite` ghi đè |
|---|---|---|
| không gì cả | 0,6–0,7 | 4,5 |
| quay 2 ms | 9,5–12,6 | 30–33 |
| ngủ 2 ms | 29–30 | 79–81 |
| ngủ 2 ms, `idle=poll` | 14–19 | 44–46 |
| `fdatasync` có ghi dữ liệu | | 55–80 |
| `fdatasync` không có gì để ghi (không I/O, không ngủ) | 0,5 | |

- **Một lệnh chép bộ nhớ trong user space cũng chậm đi 15–50 lần** sau khi dừng 2 ms. Vậy phần lớn chi phí không nằm ở ext4, cũng không nằm ở kernel. Đó là trạng thái của CPU. `pwrite` chạm vào nhiều trạng thái hơn nhiều (code kernel, xarray của page cache, folio, inode, cây extent, shadow của KASAN), nên mất nhiều hơn.
- **`fdatasync` không có gì để ghi thì không làm chậm gì**, vì nó không ngủ. Vậy cái đắt không phải lời gọi `fdatasync`, mà là việc thread ngủ.
- **Ngủ đắt hơn quay.** Khi không còn gì để chạy, vCPU thực hiện `HLT`, thoát ra host, và được chạy lại sau. `idle=poll` (vCPU quay thay vì `HLT`) lấy lại khoảng một nửa. Phần còn lại là chi phí chuyển ngữ cảnh.
- **Chỉ cần thời gian trôi là đủ.** Quay 2 ms trong user space không đụng tới gì, vậy mà vẫn làm `memcpy` chậm 15 lần. Với 200 µs thì gần như không chậm. Giải thích hợp lý nhất: máy này là máy ảo lồng nhau (QEMU/KVM trong WSL2, tức trong Hyper-V), và host đưa việc khác lên cùng lõi vật lý, nên cache L1/L2 và TLB bị đẩy ra. Máy ảo ở đây không có bộ đếm hiệu năng (PMU), nên không đo được số cache miss. Đây vẫn là **giả thuyết**, chưa được chứng minh.
- Số tuyệt đối dao động theo trạng thái của host. Ở §15.5, `pwrite` sau `fdatasync` là ~214 µs, lần này là 86–117 µs (trung bình). Cùng một phiên thì tỷ lệ giữa các dòng ổn định.

Hệ quả cho loopdb:

- **Không nên thẳng hàng frame WAL theo trang.** Đo rồi, không được gì, và sẽ tốn thêm chỗ cho mỗi frame.
- Cái giá này trả cho **độ trễ của một writer đứng một mình**: commit, ngủ trong `fdatasync`, rồi commit tiếp với CPU nguội. Với 64 kết nối, CPU không bao giờ rảnh, và `pwrite` giữ ở 15–24 µs (§15.5).
- Cách sửa nằm ngoài database. Hệ thống cần độ trễ thấp dùng `idle=poll`, `cpuidle-haltpoll` trong máy ảo, hoặc giữ `/dev/cpu_dma_latency` (PM QoS) để CPU không vào trạng thái ngủ sâu. Hoặc tự quay chờ thay vì ngủ, như `io_uring` với `SQPOLL` hay busy-poll của mạng. Tất cả đều đổi điện năng và CPU lấy độ trễ.

Phương pháp: mỗi giả thuyết có một phép đối chứng chỉ đổi đúng một biến (kích thước bản ghi, ngủ thay cho sync, quay thay cho ngủ, `lazytime`, `idle=poll`, bỏ hẳn system call). Bản build của mỗi lần chạy có sha256 riêng. `/proc/mounts` được in ra để chắc `lazytime` đã thật sự được bật.

## Câu hỏi tự kiểm tra

1. Vì sao khóa của map `start` là `pid_tgid` chứ không phải `tgid`? Viết một kịch bản hai thread mà dùng `tgid` cho độ trễ sai.
2. `stats` là `PERCPU_ARRAY` và được cộng bằng `LDX`/`ADD`/`STX` không atomic. Vì sao không có race giữa hai CPU? Có race nào khác trên cùng một CPU không (gợi ý: chương trình BPF có bị ngắt giữa chừng không)?
3. `perf_event_open(..., pid = -1, cpu = 0, ...)`: vì sao chương trình vẫn chạy trên mọi CPU? Test nào chứng minh điều đó?
4. Verifier biết `r0` sau `map_lookup_elem` có thể là NULL. Sau `if r0 == 0 goto out`, nó biết `r0` không NULL ở nhánh rơi xuống. Điều gì xảy ra với kiểu của một **bản sao** `r1 = r0` làm trước phép so sánh?
5. Consumer của ring buffer dừng ở bản ghi `BUSY` đầu tiên, dù bản ghi sau đã được nộp. Vì sao không đọc tiếp bản ghi sau rồi quay lại?
6. Ở §10.3, 8 thread cho 4 commit mỗi fsync. Nếu leader chờ 1 ms trước khi fsync (như `commit_delay` của PostgreSQL), hãy ước lượng commit/fsync, commit/s và p50 cho 1 thread và 8 thread trên đĩa virtio. So với §11.2. Trên RAM disk thì sao?
7. Lần đo `commit_delay` đầu tiên cho thấy 1 thread "nhanh hơn 74%" với độ trễ 1 ms, dù leader không bao giờ chờ. Giải thích, và nói vì sao đo xen kẽ sửa được lỗi đó mà lặp nhiều lần hơn thì không.
8. Ở §12.2, `txn` với 64 kết nối cho 12,8 commit mỗi fsync trên đĩa virtio, nhưng `batch` cho 28,9, dù cả hai chạy cùng ba câu lệnh. Dùng thời gian giữ slot để giải thích. Vì sao throughput của `txn` gần như bằng nhau trên virtio và trên RAM disk?
9. Trên RAM disk, 1 kết nối `autocommit` đạt 1.393 commit/s còn `engine` 2.957, nhưng ở 8 kết nối thì hai bên ngang nhau. Phần nào của 0,4 ms chạy song song được giữa các kết nối, và phần nào không?
10. Vì sao server không thể "đọc trước" `COMMIT` cho client `txn`? Điều kiện nào ở `ready()` giữ cho pipeline không bao giờ treo, và test nào bắt được điều kiện sai?
11. Vì sao `fl_sync` phải là `ARRAY` dùng chung với phép cộng nguyên tử, trong khi `stats` là `PERCPU_ARRAY` cộng không nguyên tử? Điều gì hỏng nếu `fl_sync` cũng per-CPU?
12. Quy tắc "chồng lên sync" có hai nửa: đang chạy lúc bắt đầu, và có sync bắt đầu trong lúc chạy. Cho một ví dụ mà chỉ nửa thứ nhất bắt được, và một ví dụ mà chỉ nửa thứ hai bắt được. Vì sao test `userfaultfd` chỉ kiểm được nửa thứ hai?
13. Ở §15.3, trên virtio `pwrite_during_sync` chậm gấp 8 `pwrite`. Vì sao đó **không** phải bằng chứng rằng fsync làm `pwrite` chậm đi? Biến nào bị lẫn vào?
14. Ở §15.5, giữ file WAL làm `fdatasync` trên ext4 nhanh gấp 4 lần. Metadata nào `fdatasync` phải ghi sau một lần ghi nối, mà không phải ghi sau một lần ghi đè? Vì sao `fsync` (không phải `fdatasync`) lại không được lợi như vậy?
15. Một A/B cho kết quả "không đổi". Kể ba cách để kiểm rằng hai bên thật sự chạy hai binary khác nhau, và một dấu hiệu trong log của loopdb lẽ ra đã lộ ra lỗi ở §15.5.
16. Ở §15.6, vì sao phép đối chứng `memcpy` có sức thuyết phục hơn mọi kprobe trong ext4? Nó loại được những giả thuyết nào cùng lúc?
17. `fdatasync` không có dữ liệu để ghi thì không làm `memcpy` sau đó chậm đi, còn ngủ 2 ms thì có. Từ hai dòng đó, suy ra cái đắt là gì. Vì sao 64 kết nối không phải trả giá này?

## Bài tập

1. **libbpf và CO-RE.** Viết lại chương trình bằng C (`SEC("tracepoint/syscalls/sys_enter_fsync")`), biên dịch bằng `clang -target bpf -g`, sinh skeleton bằng `bpftool gen skeleton`, nạp bằng libbpf. Kernel cần `CONFIG_DEBUG_INFO_BTF` (và `pahole` khi build). So số lệnh BPF của hai bản (`bpftool prog dump xlated`).
2. **Tên file.** Thêm một kprobe (hay `fentry`, cần BTF) trên `vfs_fsync_range(struct file *file, ...)`, đọc `file->f_path.dentry->d_name.name` bằng `bpf_probe_read_kernel_str`, và đưa tên file vào sự kiện. Vì sao offset của các trường đó là vấn đề nếu không có CO-RE?
3. **Chi phí.** Đo 100.000 lần `fdatasync` trên tmpfs (gần như không làm gì) có và không có fsynclat, với JIT và trình thông dịch. Chi phí mỗi lần gọi là bao nhiêu ns? So với `bpf_stats_enabled` (`run_time_ns` trong `bpftool prog show`).
4. **Group commit của loopdb.** (Đã làm: §10–§13.) Tiếp theo: thử một tải vòng mở, với client gửi theo tốc độ cố định như `pgbench --rate`. Trên đó `commit_delay` có lợi hơn không?
5. **`SIGKILL` giữa fsync.** Viết một test giết một thread trong lúc nó đang fsync (gợi ý: fsync một file lớn trên thiết bị chậm, hay `dm-delay`), rồi kiểm `fl_inflight() == 0`. Sau đó thay `start` bằng `BPF_MAP_TYPE_TASK_STORAGE`: cần thêm gì vào kernel và vào loader?
6. **Concurrency lạc quan cho `txn`.** (Đã làm: §14, [loopdb 26](../loopdb/26-optimistic-transactions.md). Kiểm bằng cách chạy lại chứ không theo tập đã đọc, vì mọi `INSERT` đều chạm cùng một lá.)
7. **Vì sao `pwrite` chậm khi fsync đang chạy.** (Đã làm: §15. Câu trả lời: nó chậm vì file lớn ra, không phải vì fsync.) Sau [loopdb 26 §5.3](../loopdb/26-optimistic-transactions.md), phần lớn thời gian giữ slot là một `pwrite` 8–24 KiB vào WAL: ~130 µs trên RAM disk (ext2), ~90 µs trên virtio (ext4), trong khi fsync chạy song song trên một file handle khác. Viết một chương trình BPF như fsynclat cho `sys_enter_pwrite64`/`sys_exit_pwrite64`, lấy histogram, rồi tách theo "có fsync nào đang chạy trên cùng file không" (dùng `fl_inflight`). Kiểm hai giả thuyết: ext2 giữ `i_rwsem` suốt `__generic_file_fsync`, và ext4 chặn ở `jbd2__journal_start` khi journal đang commit (kprobe trên hàm đó). Nếu đúng, `O_DIRECT` hay `fallocate` trước (để `pwrite` không phải đổi kích thước file) có giúp không?
8. **`pwrite` ngay sau `fdatasync` trên ext4.** (Đã làm: §15.6. Không phải do trang dùng chung, cũng không phải do mtime, mà do thread ngủ: một `memcpy` trong user space cũng chậm đi như vậy.) Ở §15.5, ghi đè ngay sau một `fdatasync` tốn ~214 µs, còn khi không sync chỉ ~8 µs. Kiểm giả thuyết "chờ writeback của trang dùng chung": kprobe `folio_wait_writeback`/`folio_wait_stable`, đo thời gian trong đó, rồi thử bản ghi thẳng hàng 8 KiB (`pwbench` với kích thước bản ghi là tham số). Nếu đúng thì nên thẳng hàng frame WAL theo trang không, và tốn gì?
9. **Đếm cache miss.** Trên máy có PMU (Linux chạy thẳng trên phần cứng, hoặc KVM có `-cpu host,pmu=on`), dùng `perf stat -e cache-misses,dTLB-load-misses` cho `pwbench memcpy 0` và `pwbench memcpy 3`. Số miss mỗi lần chép có tăng đúng như thời gian không? Thử `taskset` và `cpupower idle-set -D 0` để xem lõi nào, trạng thái C nào gây ra nó.
