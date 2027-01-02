# Tài liệu Ledgerline

[README dự án](../README.md) · [Lộ trình và trạng thái](../ROADMAP.md)

Mỗi thành phần có hai loại tài liệu: **luồng chạy** (cái gì gọi cái gì, theo thứ tự nào) và **kiến thức nền** (vì sao thiết kế như vậy, bên dưới hệ điều hành làm gì). Cuối mỗi file có câu hỏi tự kiểm tra để luyện phỏng vấn.

Bản tóm tắt thiết kế một trang (tiếng Anh): [DESIGN.md](DESIGN.md).

## Thứ tự đọc đề xuất

1. [loopdb 01 — Tổng quan và luồng chạy](loopdb/01-overview.md)
2. [OS 01 — Syscall và đường đi của I/O](os/01-syscalls-and-io.md)
3. [OS 02 — Page cache và fsync](os/02-page-cache-and-fsync.md)
4. [loopdb 02 — Storage và hệ điều hành](loopdb/02-storage-and-os.md)
5. [loopdb 03 — WAL và khôi phục](loopdb/03-wal-and-recovery.md)
6. [loopdb 04 — Giao dịch, snapshot, cache](loopdb/04-transactions-and-snapshots.md)
7. [loopdb 05 — B+tree](loopdb/05-btree.md)
8. [loopdb 06 — Kiểm thử](loopdb/06-testing.md)
9. [loopdb 07 — Tầng SQL: parser, planner, executor, giao dịch](loopdb/07-sql-layer.md)
10. [OS 03 — epoll, io_uring, IOCP](os/03-epoll-and-io-models.md)
11. [loopdb 08 — Giao thức PostgreSQL, server, socket trong kernel](loopdb/08-pg-wire-protocol.md)
12. [OS 04 — Process, thread, bộ nhớ ảo, kill](os/04-processes-threads-memory.md)
13. [ledger 01 — Sổ cái kép, cổng EventBus, luồng settlement](ledger/01-overview-and-flows.md)
14. [ledger 02 — At-most-once, at-least-once, effectively once](ledger/02-delivery-semantics.md)
15. [loopmq 01 — Thay đổi để làm bus thật: OffsetFetch, data race, offset bền](loopmq/01-integration-changes.md)
16. [OS 05 — Thay file nguyên tử, đóng socket, độ trễ loopback](os/05-atomic-replace-and-socket-teardown.md)
17. [loopmq 02 — Event loop, group commit, watermark bền, long-poll, số đo và so với Redpanda](loopmq/02-event-loop-group-commit.md)
18. [OS 06 — Bên trong event loop: epoll trong kernel, eventfd, timer, SIGPIPE, sanitizer](os/06-event-loop-internals.md)
19. [ledger 03 — Chaos test: kill -9 database, broker và worker trong lúc settle](ledger/03-chaos-testing.md)
20. [exchange 01 — Outbox: gateway không còn đánh rơi kết quả khớp lệnh](exchange/01-outbox.md)
21. [loopdb 09 — Mô phỏng mất điện: ghi lại I/O, dựng lại đĩa sau khi cắt điện](loopdb/09-power-loss.md)
22. [loopdb 10 — Fuzz parser và giao thức: hai lỗi hạ được server](loopdb/10-fuzzing.md)
23. [loopdb 11 — Group commit: nhiều giao dịch, một lần fsync](loopdb/11-group-commit.md)
24. [loopdb 12 — Đăng nhập bằng SCRAM-SHA-256](loopdb/12-scram-authentication.md)
25. [loopmq 03 — Mô phỏng mất điện: khi nào một bản ghi thật sự bền](loopmq/03-power-loss.md)
26. [loopdb 13 — Phân quyền theo user: owner, GRANT, REVOKE](loopdb/13-privileges.md)
27. [loopdb 14 — Panic khi đang giữ khóa: dừng hẳn, khởi động lại, khôi phục](loopdb/14-panic-safety.md)
28. [ledger 04 — Worker đăng nhập bằng mật khẩu, chỉ với quyền tối thiểu](ledger/04-least-privilege.md)
29. [loopdb 15 — TLS bằng sidecar loopdb-tls: SSLRequest, ALPN, CVE-2021-23214](loopdb/15-tls.md)
30. [ops 00 — Kế hoạch giai đoạn 6: tự viết loopbox (thay Docker) và loopkube (thay Kubernetes)](ops/00-plan-loopbox-loopkube.md)
31. [loopbox 01 — Một tiến trình bị cô lập: namespace, pivot_root và init PID 1](loopbox/01-namespaces-pivot-root.md)
32. [loopbox 02 — Giới hạn tài nguyên bằng cgroup v2: memory, CPU, số tiến trình](loopbox/02-cgroups-v2.md)
33. [loopbox 03 — Siết quyền: capability, no_new_privs, rootfs chỉ đọc, seccomp tự viết](loopbox/03-privileges-seccomp.md)
34. [loopbox 04 — Vòng đời không cần daemon: create/start qua FIFO, monitor, khóa thay pid, xóa an toàn](loopbox/04-lifecycle.md)
35. [loopbox 05 — Image: Boxfile, layer địa chỉ theo nội dung, tar chuẩn tắc, overlayfs trong namespace của container](loopbox/05-images.md)
36. [loopbox 06 — Mạng: rtnetlink tự viết, bridge + veth, init tự kéo veth vào namespace, lease có khóa, proxy publish port](loopbox/06-network.md)
37. [loopkube 01 — API server: trạng thái trong loopdb, resourceVersion cùng giao dịch, watch long-poll, 409/410/503, client pgwire tự viết](loopkube/01-api-server.md)
38. [loopkube 02 — Node agent: lease, reconcile pod ↔ container loopbox, backoff, probe, token và NodeRestriction](loopkube/02-node-agent.md)
39. [loopbox 07 — exec: pidfd chống pid bị dùng lại, cgroup trước namespace, đúng giới hạn của COMMAND qua exec.conf](loopbox/07-exec.md)
40. [loopkube 03 — Scheduler: lọc, chấm điểm, bind có điều kiện trong giao dịch, hai scheduler không làm node quá tải](loopkube/03-scheduler.md)
41. [loopbox 08 — Volume: thư mục của host trong container, đi từng thành phần để symlink trong image không đổi được chỗ mount](loopbox/08-volumes.md)
42. [loopkube 04 — Controller: ReplicaSet, StatefulSet ghim node theo volume, Job, node lifecycle, vì sao pod có dữ liệu không bị dời đi](loopkube/04-controllers.md)
43. [loopkube 05 — Service và Secret: endpoints theo readiness, proxy trên node, `/etc/hosts` ghi tại chỗ, secret chỉ trên tmpfs và chỉ node có pod dùng mới đọc được](loopkube/05-services-secrets.md)
44. [loopkube 06 — Bảo mật control plane: CA riêng của cụm, TLS 1.3, handshake và token nằm ở đâu, token 256 bit chỉ lưu hash, client không gửi token qua HTTP ra mạng, `loopctl`](loopkube/06-control-plane-security.md)
45. [ops 01 — Ledgerline chạy trên loopkube: image từ `scratch`, JRE jlink, sidecar TLS trong một container, manifest theo bước, secret không qua argv hay env](ops/01-ledgerline-on-loopkube.md)
46. [ops 02 — Chaos trên loopkube: sáu loại sự cố (pod, tiến trình, OOM, agent, node, control plane) trong lúc settle, không bao giờ hai writer, và Job sinh ra từ lỗ hổng chaos tìm thấy](ops/02-chaos-on-loopkube.md)
47. [loopdb 16 — Thống kê cho planner: ANALYZE, reservoir sampling, ước lượng số giá trị khác nhau, MCV + histogram, số dòng trên từng node của EXPLAIN, q-error đo được](loopdb/16-statistics.md)
48. [kernel 01 — loopq: hàng đợi thông điệp viết thành kernel module (misc device), `copy_from_user`, mutex, wait queue và lost wake-up, poll, ioctl, memcg, chạy trong QEMU với KASAN, lockdep, kmemleak](kernel/01-loopq-char-device.md)
49. [loopdb 17 — Cost model: chi phí khởi động và tổng, hằng số đo trên máy thật, cache dịch chỗ giao nhau index/full scan, ORDER BY ... LIMIT qua index và bẫy NULL, `SET enable_*`, đường nóng không đọc thống kê](loopdb/17-cost-model.md)
50. [loopdb 18 — Hash join và merge join: khóa chỉ chọn ứng viên, bảng băm chỉ giữ hash và hạt giống ngẫu nhiên, thứ tự của bảng đầu cho merge ("interesting orders"), tìm kiếm chính xác khi thứ tự join cố định](loopdb/18-join-methods.md)
51. [loopdb 19 — Thứ tự join bằng quy hoạch động: dòng giữ bố cục của FROM, gom ON và WHERE của dãy INNER JOIN, DP trên tập con kiểu System R và vì sao chính xác, chi phí tuyến tính theo số dòng ngoài, LEFT JOIN là rào chắn, `join_collapse_limit`](loopdb/19-join-order.md)
52. [loopdb 20 — Viết lại truy vấn: gấp hằng số, LEFT JOIN thành INNER JOIN bằng phân tích NULL, bộ lọc một lần, lớp tương đương có hằng, bỏ LEFT JOIN thừa trên khóa duy nhất](loopdb/20-rewrites.md)
53. [loopdb 21 — Subquery thành semi-join và anti-join: `EXISTS`, `IN`, `NOT IN` với NULL, phạm vi tên, semi-join trên khóa duy nhất thành inner join](loopdb/21-subqueries.md)
54. [loopdb 22 — Thực thi theo vector: lô có kiểu, lỗi giống hệt executor từng dòng, GROUP BY theo cột, vì sao chỉ nhanh 2–3,5 lần](loopdb/22-vectorized.md)
55. [loopdb 23 — TPC-H (một phần): 10/22 câu khớp SQLite, `CASE`, tách phần chung của OR và bộ lọc suy ra (Q19), quét lá theo lô trong join, so với SQLite](loopdb/23-tpch.md)
56. [kernel 02 — task_io_stat: một system call mới cho Linux 6.12 (bảng syscall, `SYSCALL_DEFINE` và `pt_regs`, tra PID dưới RCU, `ptrace_may_access`, seqlock khi cộng các thread, struct mở rộng được kiểu `clone3`/`openat2`), bộ đếm fsync theo tiến trình](kernel/02-task-io-stat-syscall.md)
57. [loopdb 24 — subquery tổng quát: SubPlan cho scalar/`IN`/`EXISTS` ở mọi chỗ, tương quan mọi độ sâu, nhớ kết quả theo giá trị ngoài, subquery trong FROM, `WITH`, `count(DISTINCT)`, `substr`, TPC-H 22/22 khớp SQLite, SubPlan so với khử tương quan](loopdb/24-subqueries.md)
58. [loopdb 25 — `IN` trên subquery phức tạp (GROUP BY, join, ...) thành join như `ANY_subquery` của PostgreSQL: phát hiện tương quan bằng capture, subquery gộp nhóm là duy nhất nên semi join thành inner join, ước lượng HAVING, Q18 758 → 444 ms](loopdb/25-in-subquery-joins.md)
59. [kernel 03 — fsynclat: đo độ trễ fsync bằng eBPF viết tay, không libbpf hay clang (trình hợp dịch BPF nhỏ, verifier và ba cách nó từ chối, map per-CPU, histogram log2 không vòng lặp, gắn vào tracepoint qua perf event, đọc ring buffer bằng acquire/release), đối chiếu với `task_io_stat` của K2](kernel/03-ebpf-fsync-latency.md)
60. [loopdb 26 — giao dịch lạc quan kiểm bằng cách chạy lại: ghi không cần slot, digest kết quả client thấy, COMMIT chạy lại trên trạng thái mới nhất hay trả `40001`; checkpoint không chờ snapshot lạc quan; `txn` 64 kết nối 1.358 → 2.558 commit/s](loopdb/26-optimistic-transactions.md)

## Theo thành phần

| Thành phần | Ngôn ngữ | Tài liệu | Trạng thái |
|---|---|---|---|
| loopdb — database | Rust | [loopdb/](loopdb/01-overview.md) | Storage engine, SQL và giao thức PostgreSQL xong (JDBC chạy được); `ANALYZE` và số dòng ước lượng trong `EXPLAIN`; planner chọn đường truy cập và cách join (nested loop, hash, merge) theo chi phí |
| loopmq — message queue | C++ | [loopmq/](loopmq/01-integration-changes.md) và [tài liệu gốc](../loopmq/docs/00-overview.md) | Event loop (epoll/WSAPoll), group commit, watermark bền, long-poll; cùng bậc Redpanda trên tải bền đơn giản |
| ledger — sổ cái + EventBus | Java | [ledger/](ledger/01-overview-and-flows.md) | Chạy trên loopdb và PostgreSQL; bus loopmq, Redpanda, in-memory |
| exchange — sàn giao dịch | Java | [exchange/](exchange/01-outbox.md) và [tài liệu gốc](../exchange/docs/architecture.md) | Phát `trading-executions` dạng JSON mà `ledger/` đọc được, qua outbox bền (at-least-once) |
| loopbox — container runtime (thay Docker) | Rust | [loopbox/](loopbox/01-namespaces-pivot-root.md) | A1 namespace, `pivot_root`, init PID 1; A2 cgroup v2 (memory, CPU, pids); A3 capability, no_new_privs, seccomp; A6 vòng đời không daemon (create/start/kill/wait/delete/ps/logs); A4 image (Boxfile, build tái lập, kiểm hash mỗi lần chạy, overlayfs); A5 mạng (rtnetlink tự viết, bridge, veth, publish port); `exec` chịu đúng giới hạn của COMMAND; `--volume` thư mục hoặc file (nosuid, nodev, chống symlink) |
| loopkube — orchestrator (thay Kubernetes) | Go (chỉ thư viện chuẩn) | [loopkube/](loopkube/01-api-server.md) | B1 API server lưu trạng thái trong loopdb (client pgwire + SCRAM + TLS tự viết, optimistic concurrency, `/status`, `/binding`, watch long-poll, compact → `410`, `503` khi DB chết, tài khoản DB quyền tối thiểu); B2 node agent (lease, restart có backoff, probe, nhận lại container sau kill -9, token + NodeRestriction); B3 scheduler (bind kiểm sức chứa trong giao dịch, `Unschedulable` kèm lý do); B4 controller (ReplicaSet, StatefulSet có volume và ghim node, node lifecycle, garbage collection); B5 Service (endpoints, proxy trên node, `/etc/hosts`) và Secret (tmpfs, quyền đọc theo node); B6 TLS 1.3 với CA riêng của cụm (`init`), token theo danh tính, `loopctl` đọc manifest JSON |
| kernel — Linux kernel module | C | [kernel/](kernel/01-loopq-char-device.md) | K1 `/dev/loopq`: hàng đợi thông điệp (misc device), đọc/ghi chặn và không chặn, poll/epoll, ioctl, memcg; 12 test trong QEMU với kernel debug (KASAN, lockdep, kmemleak), checkpatch `--strict` sạch; K2 system call `task_io_stat` (patch series cho 6.12) với bộ đếm fsync, 9 test trong QEMU; K3 `fsynclat`: độ trễ fsync bằng eBPF viết tay, 9 test trong QEMU với JIT và trình thông dịch |
| Kiến thức hệ điều hành dùng chung | — | [os/](os/01-syscalls-and-io.md) | 6 bài |

## Quy ước

- Số đo luôn ghi kèm ngày, máy và cách chạy lại. Chưa đo thì ghi "chưa đo".
- So sánh với hệ thống thật (PostgreSQL, SQLite, InnoDB, Kafka) chỉ nêu những gì có trong tài liệu chính thức hoặc mã nguồn của chúng.
- Mỗi giới hạn cố ý đều ghi rõ, kèm hướng nâng cấp.
