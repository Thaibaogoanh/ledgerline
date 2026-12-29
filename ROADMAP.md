# Lộ trình, trạng thái và test list

[README](README.md) · [Tài liệu](docs/README.md)

Ký hiệu: ✅ xong (có bằng chứng) · 🟡 đang làm · ⬜ chưa làm.

## Giai đoạn

| # | Giai đoạn | Trạng thái | Bằng chứng khi xong |
|---|---|---|---|
| 0 | Dựng monorepo, nhập `exchange/` và `loopmq/` giữ lịch sử | ✅ 2026-12-02 | `git log -- exchange/ loopmq/` |
| 1 | loopdb storage engine: trang, WAL, khôi phục, snapshot, B+tree | ✅ 2026-12-02 | 15 test xanh; crash harness 200 lần kill, 0 vi phạm |
| 2 | loopdb SQL: catalog, kiểu dữ liệu, parser, executor, giao thức PostgreSQL (psql + JDBC) | ✅ 2026-12-02 | 45 test Rust xanh; JDBC 23/23 check; 4.803 truy vấn khớp SQLite |
| 3 | Nối vào sàn: back-office ghi sổ cái vào loopdb; cổng `EventBus` chạy cả Redpanda và loopmq | ✅ 2026-12-03 (Kafka/PostgreSQL chạy thật trên máy dev ở giai đoạn 4: 69/69) | Cùng `EventBusContract` + pipeline xanh trên loopmq và in-memory; job CI `ledger` chạy thêm Redpanda + PostgreSQL với `LEDGERLINE_REQUIRE` |
| 4 | Nâng loopmq: fsync theo batch, event loop epoll, Java client | ✅ 2026-12-03 | 16 producer: ~1.400 → ~6.500 bản ghi bền/s; long-poll 1,2–1,4 ms thay 22–26 ms; cùng bậc Redpanda trên cùng tải ([loopmq 02](docs/loopmq/02-event-loop-group-commit.md)) |
| 5 | Chứng minh: chaos (kill DB/MQ giữa giao dịch), benchmark, dashboard, design doc, video demo | 🔄 chaos ✅ outbox ✅ demo sống ✅ | Bảng số liệu + sổ cái cân sau mọi lần kill |
| 6 | Tự viết container runtime (loopbox, Rust) và orchestrator (loopkube, Go), rồi chạy Ledgerline trên đó ([kế hoạch](docs/ops/00-plan-loopbox-loopkube.md)) | 🟡 | Không dùng Docker/Kubernetes có sẵn: namespace, cgroup v2, seccomp, image, mạng tự viết; API server lưu trạng thái trong loopdb; chaos (xóa pod, kill node agent, OOM) mà sổ cái vẫn khớp |
| + | (Tùy chọn) Trợ lý AI cho trader qua AgentGuard | ⬜ | Demo chặn PII, citation giả |

## Test list

### loopdb — giai đoạn 1 ✅

- [x] CRC-32 đúng vector chuẩn; lật 1 bit trong trang → `Corrupt`
- [x] CLOCK giữ trang nóng qua một lần quét lớn; trang bị loại vẫn đọc được khi đang giữ `Arc`
- [x] B+tree khớp `BTreeMap`: 6 seed × 25 lần mở lại, rollback, checkpoint, cache 16 trang
- [x] 200.000 key → cây ≤ 3 tầng; cell quá lớn → `TooLarge`
- [x] Cắt WAL ở 60 vị trí ngẫu nhiên → đúng commit đầy đủ cuối cùng
- [x] Lật 1 byte giữa commit thứ 20 → còn đúng 19 commit
- [x] Mutation: nhận frame chưa commit → test khôi phục đỏ
- [x] Snapshot: reader cũ không thấy commit mới; không bao giờ đọc nửa giao dịch (4 reader, 300 commit)
- [x] Checkpoint tôn trọng reader cũ; reset WAL khi reader đóng
- [x] Single writer: writer thứ hai hết hạn chờ → `Busy`
- [x] Crash harness: 200 lần kill cứng, 35.334 giao dịch đã ACK, 0 mất, 0 dở dang
- [ ] Mất điện thật trong VM (giai đoạn 5)

### loopdb — giai đoạn 2 ✅

- [x] Catalog: CREATE TABLE / INDEX bền qua restart (`data_survives_reopen`), ROLLBACK DDL không để lại bảng
- [x] Mã hóa key giữ thứ tự (memcomparable) cho số nguyên âm/dương, text có byte 0, NULL, key nhiều cột
- [x] Parser: bảng ưu tiên toán tử, kết hợp trái, NOT IN/BETWEEN/LIKE, mã lỗi `42601`
- [x] Logic ba giá trị: `NULL AND false`, `NOT IN (.., NULL)`, aggregate trên tập rỗng
- [x] Ràng buộc: `23505` (PK, UNIQUE index, khi UPDATE đổi khóa), `23502`; câu lệnh nhiều dòng lỗi không để lại gì
- [x] Index phụ: backfill khi tạo, được chọn bởi planner (EXPLAIN), bảo trì đúng qua 2.400 thao tác ngẫu nhiên so với mô hình
- [x] Giao dịch: ROLLBACK, trạng thái hỏng `25P02`, ghi trên snapshot cũ → `40001`, snapshot isolation giữa hai session
- [x] Executor: differential test với SQLite, 20 seed, **4.803 truy vấn + 3.277 câu lệnh khớp**; mutation (biên `>=`) bị bắt ở seed 1
- [x] Giao thức (client tự viết, mức byte): thứ tự message simple/extended, bỏ qua tới Sync sau lỗi, chặn độ dài 2 GiB, giới hạn kết nối `53300`
- [x] Client treo khi giữ writer → `FATAL 25P03` sau timeout, rollback, writer khác chạy tiếp
- [x] JDBC thật (pgjdbc 42.7.7): batch, tham số có kiểu, kết quả binary, giao dịch, mã lỗi, NULL → 23/23
- [x] Tối ưu có đo: B+tree đọc zero-copy + chèn tại chỗ → INSERT 165 → 17,6 µs, SELECT theo khóa 79 → 27 µs
- [x] `psql` thật: xong ở giai đoạn 5 ([smoke.sh](loopdb/tests/psql/smoke.sh))
- [ ] Fuzz parser (input ngẫu nhiên không được panic): giai đoạn 5
- [x] Group commit: xong ở giai đoạn 5
- [x] Xác thực SCRAM-SHA-256: xong ở giai đoạn 5
- [x] TLS: trước khi chạy ngoài localhost ([loopdb 15](docs/loopdb/15-tls.md))

### loopmq — đã làm trước giai đoạn 0 ✅

- [x] Torn tail được cắt khi khôi phục (test hồi quy)
- [x] Khởi động lại nạp mọi segment, không cấp trùng offset (test hồi quy)
- [x] Retention xong rồi khởi động lại vẫn tiếp tục offset (test hồi quy)
- [x] FsyncPolicy: đếm đúng số lần fsync; số đo ~20.600 / ~19.100 / ~1.500 lần ghi mỗi giây

### Giai đoạn 3: sổ cái + EventBus ✅ (máy dev); ⏳ phần Kafka/PostgreSQL chờ lần chạy CI đầu tiên

Module `ledger/` ([ledger 01](docs/ledger/01-overview-and-flows.md)). Máy dev: **44 test Java xanh**; `mq_tests` **19/19**.

- [x] `EventBusContract` (10 test) xanh trên InMemory và **loopmq thật** (process `loopmq-broker`)
- [ ] `EventBusContract` trên **Redpanda**: viết xong, chạy ở CI (máy dev không có Docker)
- [x] kill -9 broker: bản ghi đã ACK + offset đã commit còn nguyên; client báo lỗi ngay khi broker chết; api key lạ trả lỗi
- [x] Sổ cái kép trên **loopdb**: 5 chân cân theo asset, phí, idempotent theo `executionId`, REJECTED là quyết định cuối cùng, self-trade, chặn tràn số
- [ ] Cùng bộ test sổ cái trên **PostgreSQL 17**: viết xong, chạy ở CI
- [x] 8 luồng tranh một tài khoản: đúng 40/80 lệnh qua, không âm, retry `40001` xảy ra (79–105 lần mỗi lần chạy)
- [x] kill -9 loopdb giữa 300 lần ghi → đủ 300, không trùng, bất biến đúng (80 vòng liên tiếp sạch sau khi tắt `assert` nội bộ của pgjdbc trong test JVM; 1 lần đỏ trước đó chưa rõ nguyên nhân, chưa tái hiện)
- [x] Pipeline (loopmq → worker → loopdb): 150 trade + 10 trùng + 2 poison khớp mô hình; crash giữa DB commit và offset commit → giao lại 20, áp dụng 0 lần thêm
- [x] Bất biến kiểm sau mọi test: tổng mỗi asset = 0, balance = SUM(postings), không âm, không posting mồ côi
- [x] Mutation: bỏ cổng idempotency → 6 test đỏ
- [x] loopmq: data race nhiều producer (mutation bỏ khóa batch → test đỏ), offset ghi nguyên tử + fsync, OffsetFetch, `Stop()` không treo, chương trình `loopmq-broker`
- [x] Tối ưu có đo: JDBC batch + một giao dịch mỗi batch → ~107 → ~350 settlement/s (laptop, một lần chạy)
- [ ] Nối với `exchange` đang chạy (`Main settle --bus kafka://localhost:9092`): cần Docker; giai đoạn 5
- [ ] Gateway của exchange publish fire-and-forget → cần outbox phía engine: giai đoạn 5

### Giai đoạn 4: event loop, group commit, long-poll ✅

[loopmq 02](docs/loopmq/02-event-loop-group-commit.md), [OS 06](docs/os/06-event-loop-internals.md). `mq_tests` **26/26** trên MinGW/WSAPoll, g++/epoll, clang+TSan, clang+ASan+UBSan; Java **69/69** gồm Redpanda và PostgreSQL 17.

- [x] Event loop 1 thread (epoll / WSAPoll / poll), non-blocking, mute kết nối khi đang xử lý, response đúng thứ tự, `ConnId` không tái dùng
- [x] Thread lưu trữ: group commit cho Produce (320 request → 40 fsync), gom commit offset (180 commit → 60 lần ghi file)
- [x] Watermark bền: consumer không thấy bản ghi trước fsync
- [x] Fetch v2 long-poll, timer min-heap; client Java dùng long-poll, `close()` cắt ngang được
- [x] `MSG_NOSIGNAL` (lỗi SIGPIPE tiềm ẩn từ giai đoạn 3), `SO_EXCLUSIVEADDRUSE` trên Windows, port 0
- [x] Mutation: bỏ watermark / ACK trước fsync / bỏ `busy` / không đánh thức Fetch chờ → mỗi cái làm test đỏ
- [x] TSan trong CI (`vm.mmap_rnd_bits=28`)
- [x] Benchmark trước/sau 3 lần chạy ([số thô](loopmq/bench/phase4-windows.txt)); ablation `--group-commit off` cho thấy phần tăng là nhờ gom fsync, không phải nhờ epoll
- [x] Phát hiện khi đo: mỗi Fetch mở lại file segment → ~13 ms trên Windows (nhiều khả năng antivirus quét file mới ghi); giữ handle đọc mở sẵn → long-poll 16 ms → 1,3 ms
- [x] So với Redpanda v24.3.18, cùng client, cùng VM: 2.588–2.995 vs 1.830–2.160 bản ghi bền/s; p99 ACK 10–12 vs 22–31 ms; e2e p50 3,6–4,3 vs 3,0–3,3 ms ([số thô](loopmq/bench/phase4-vs-redpanda.txt)); đã ghi rõ giới hạn của phép so sánh
- [ ] Nhiều partition và fsync song song; zero-copy `sendfile` cho Fetch

### Giai đoạn 5: chứng minh 🔄

- [x] Chaos test ([ledger 03](docs/ledger/03-chaos-testing.md)): kill -9 ngẫu nhiên **loopdb, loopmq và tiến trình worker** trong 20 s (~4.300 lệnh khớp, 18–20 lần kill) → không mất, không trùng, số dư khớp mô hình, bất biến đúng; xanh 5/5 lần với seed 11, và với seed 1, 2
- [x] Mutation "commit offset trước DB" → chaos test đỏ (thiếu 209 lệnh). Phiên bản đầu (worker là thread, không bị kill) đã để mutation này lọt: ghi lại thành bài học
- [x] `SettlementWorker.runResilient`: mất bus/DB → bỏ consumer, chờ lùi 0,1 → 2 s, subscribe lại từ offset đã commit; subscribe lười (worker khởi động được khi broker đang chết)
- [x] Mất điện mô phỏng cho loopdb ([loopdb 09](docs/loopdb/09-power-loss.md)): trace write/truncate/fsync trong `fileio`, dựng lại đĩa ở **mọi** điểm cắt (mất / giữ / rách 512 B phần chưa fsync) → 1.115 trạng thái, mọi giao dịch đã ACK còn, nguyên tử, không lỗ hổng. Mutation: bỏ fsync commit → đỏ; bỏ fsync checkpoint → đỏ (cả hai đều lọt qua chaos test và crash harness); dùng lại salt WAL → xanh, đã giải thích
- [x] Mất điện mô phỏng cho outbox gateway ([exchange 01 §9](docs/exchange/01-outbox.md#9-mô-phỏng-mất-điện-bốn-lỗi-trong-bản-đầu)): 103.264 trạng thái đĩa, có cả fsync lỗi và tên file chưa bền. **Bốn lỗi có sẵn** được xác nhận trên logic cũ và sửa (nặng nhất: đĩa đầy giữa một `append` làm mất mọi entry sau đó ở lần khởi động lại); 10/10 mutation bị bắt
- [x] Mất điện mô phỏng cho loopmq ([loopmq 03](docs/loopmq/03-power-loss.md)): lớp `Disk` dưới segment và offsets, 117.978 trạng thái đĩa, 21/21 mutation bị bắt. **Bảy lỗi có sẵn** được sửa, gồm: ACK bản ghi chưa bền khi fsync lúc roll lỗi; bản ghi chỉ ở page cache được coi là bền sau restart; retention tạo lỗ offset khi producer lệch giờ (workload ngẫu nhiên tìm ra)
- [x] loopmq kiểm tên do client gửi ([loopmq 03 §8](docs/loopmq/03-power-loss.md#8-tên-do-client-gửi-lên)): trước đây group chứa `|` làm broker chết ở mọi lần khởi động sau, topic `../x` ghi ra ngoài thư mục dữ liệu
- [ ] Reset cứng VM / LazyFS
- [x] Outbox phía exchange ([exchange 01](docs/exchange/01-outbox.md)): thay queue RAM + `send` fire-and-forget bằng log file (CRC, cắt đuôi rách) + cursor bền + relay một thread chờ đủ ACK; at-least-once, ledger loại trùng. 7 unit test + `OutboxKafkaIT` với Redpanda thật (sinh 300 kết quả lúc broker chết → khởi động lại → 300/300 trên topic, đúng thứ tự); 2 mutation bị bắt
- [x] Lỗi tìm ra nhờ IT: `send()` chặn `max.block.ms` cho **từng** bản ghi khi broker chết (205 s → 5 s sau khi bỏ batch ở future thất bại đầu tiên)
- [x] Test gateway vào CI; sửa `OrderResourceTest` đỏ sẵn từ khi import (`jwt-public-key=""` không inject được vào `String`)
- [x] Demo sống ([scripts/demo-live.sh](scripts/demo-live.sh), [exchange 01 §8](docs/exchange/01-outbox.md#8-chạy-thật-exchange--outbox--redpanda--ledger--loopdb)): gateway thật đặt lệnh qua REST khi Kafka chết → kill -9 → gateway #2 trên cùng outbox → 40/40 execution vào ledger đúng một lần, bất biến đúng; chạy trong CI. Thêm `Main fund` / `Main report`
- [x] Lỗi có sẵn #1, tìm ra nhờ demo: thiếu lz4 (Quarkus BOM loại `org.lz4`), nên **mọi** `send` của gateway prod thất bại, trước đây chỉ để lại một dòng log. Sửa: dependency `at.yawk.lz4`; relay log nguyên nhân gốc; IT dùng đúng cấu hình producer production (đã kiểm: gỡ lz4 thì IT đỏ)
- [x] Lỗi có sẵn #2: engine đếm `executionId` từ 1 sau mỗi lần khởi động, nên ledger bỏ giao dịch mới như `DUPLICATE`. Sửa: `executionIdBase` = thời điểm khởi động × 10⁶; test `executionIdsStartAfterTheGivenBase…`
- [x] Design doc một trang ([docs/DESIGN.md](docs/DESIGN.md), tiếng Anh): kiến trúc, chuỗi bảo đảm từng chặng, quyết định + đánh đổi, bằng chứng, lỗi tìm ra, giới hạn. Demo: `scripts/demo-live.sh`. Video demo: chưa (cần người dùng quay)
- [x] Fuzz loopdb ([loopdb 10](docs/loopdb/10-fuzzing.md)): đột biến có seed trong `cargo test` (parser 30.000 câu, thực thi 3.000 câu, giao thức 400 kết nối TCP). **Hai lỗi hạ được server**: (1) `SELECT ((((…1))))` 100.000 tầng làm tràn stack và abort cả process → giới hạn chiều cao cây biểu thức 1.000 (`54001`), kèm test 998 tầng phải chạy đúng trên stack 2 MiB; (2) số phần tử `-1` trong Bind/Parse → `Vec::with_capacity` panic, rò slot kết nối → `08P01` + `SlotGuard` trả slot trong `Drop`. SQLite diff vẫn khớp 4.803 truy vấn
- [x] loopdb group commit ([loopdb 11](docs/loopdb/11-group-commit.md)): leader/follower, reader chỉ thấy dữ liệu đã fsync; 16 thread 1.226 → 4.648 commit/s, p99 350 → 11 ms, 1 thread không đổi. 7/7 mutation bị bắt, mất điện mô phỏng nhiều luồng, crash harness 4 writer
- [x] Lỗi có sẵn, tìm ra khi thiết kế: khôi phục checkpoint các frame chỉ nằm trong page cache mà chưa fsync WAL; `BEGIN; INSERT` song song nhận `40001` dù chưa đọc gì
- [x] loopdb SCRAM-SHA-256 ([loopdb 12](docs/loopdb/12-scram-authentication.md)): mật mã tự viết khớp vector RFC; verifier dùng chung được với PostgreSQL 16 cả hai chiều; `psql` 16 thật và pgjdbc đăng nhập được; 8/8 mutation bị bắt
- [x] Hạn giờ đăng nhập 10 giây: trước đây một kết nối im lặng chiếm slot vô thời hạn. Không có `--auth-file` thì từ chối nghe ngoài loopback
- [x] loopdb phân quyền theo user ([loopdb 13](docs/loopdb/13-privileges.md)): superuser trong file tài khoản, chủ bảng, `GRANT`/`REVOKE` `SELECT/INSERT/UPDATE/DELETE` trên bảng và `CREATE` trên database; ghi có đọc phải có `SELECT`; grant nằm trong catalog nên có giao dịch; `psql` 16 thật trong CI
- [x] loopdb panic khi đang giữ khóa ([loopdb 14](docs/loopdb/14-panic-safety.md)): trước đây mọi câu lệnh sau đó đều panic mãi trong khi server vẫn sống. Giờ database đánh dấu hỏng (mutex poison hoặc leader chết giữa fsync), SQL nhận `57P02`, server thoát để supervisor khởi động lại và khôi phục; panic không để lại dữ liệu chung sửa dở thì chỉ rollback giao dịch đó. 10/10 mutation bị bắt
- [x] Ledger đăng nhập loopdb bằng mật khẩu, quyền tối thiểu ([ledger 04](docs/ledger/04-least-privilege.md)): `PGUSER`/`PGPASSWORD`, từ chối mật khẩu trong URL; `migrate --grant-worker`; worker chỉ `INSERT`/`SELECT` nhật ký và bút toán (không sửa/xóa lịch sử). Contract chạy trên loopdb và PostgreSQL 17.12: 7 câu cấm đều `42501` ở cả hai; ChaosTest chạy bằng tài khoản worker; 5/5 mutation bị bắt
- [x] loopdb TLS ([loopdb 15](docs/loopdb/15-tls.md)): sidecar `loopdb-tls` (Go, chỉ thư viện chuẩn) nói `SSLRequest`/`GSSENCRequest`/`CancelRequest` và TLS trực tiếp kèm ALPN `postgresql`; từ chối plaintext trước bước mật khẩu, chống chèn byte trước handshake (CVE-2021-23214), không chịu đứng trước loopdb `trust`. psql 17 và pgjdbc thật với `verify-full`; 8/8 mutation bị bắt. Không có channel binding

### Giai đoạn 6: loopbox (thay Docker) và loopkube (thay Kubernetes) 🟡

- [x] A1 cô lập tiến trình ([loopbox 01](docs/loopbox/01-namespaces-pivot-root.md)): namespace mount/PID/UTS/IPC/net, `pivot_root` rồi gỡ root cũ, `/proc` mới, `/dev` tmpfs tối thiểu, init PID 1 thu dọn mồ côi và chuyển tiếp signal (không chuyển tiếp Ctrl-C hai lần), PDEATHSIG. 13 test chạy bằng root trên rootfs busybox (0 zombie với 100 mồ côi, không đọc được file host, SIGTERM tới trap); 17/17 mutation bị bắt
- [x] A2 cgroup v2 ([loopbox 02](docs/loopbox/02-cgroups-v2.md)): `--memory` (không swap, OOM kill cả nhóm, báo OOM từ `memory.events`), `--cpus` (đo được 0,500 nhân với `--cpus 0.5`), `--pids` (100 lần fork → tối đa 16 task); init tự vào cgroup trước khi fork; cgroup namespace; dọn bằng `cgroup.kill` + `rmdir`. Sửa lỗi A1: tiến trình giám sát bị `pivot_root` kéo theo. 30/30 mutation bị bắt
- [x] A3 siết quyền ([loopbox 03](docs/loopbox/03-privileges-seccomp.md)): mặc định không capability nào (`--cap-add` từng cái, ambient cho user khác root), `no_new_privs` (setuid-root bị bỏ qua, có đối chứng trên host), `--user`, `--read-only` + `/tmp` tmpfs, che và khóa `/proc` (sysrq, `/proc/sys`, kcore), init chỉ giữ `CAP_KILL`, seccomp BPF tự viết (kiểm arch, x32 — kernel WSL có bật x32 —, `clone` có cờ namespace, `clone3` → `ENOSYS`, Shocker) kiểm bằng trình thông dịch BPF và `loopbox probe` trên kernel thật. 49/49 mutation bị bắt
- [x] A6 vòng đời không daemon ([loopbox 04](docs/loopbox/04-lifecycle.md)): `create`/`start` tách bằng `exec.fifo` mở lại qua `O_PATH` (như runc), monitor riêng mỗi container (setsid, log pipe, ghi mã thoát), sống/chết hỏi bằng `flock` chứ không tin pid (`kill -9` monitor → `stopped`, exit `unknown`), `kill` qua pidfd + kiểm cgroup và `KILL` qua `cgroup.kill`, log xoay vòng có trần, `delete` từ chối khi còn mount bên dưới, không đi theo symlink, không đụng cgroup cùng tên khác id. Bơm log phải là tiến trình: sau `unshare(CLONE_NEWPID)` kernel cấm tạo luồng. 7 test + 8 unit test (61 test toàn loopbox); mutation 67/67 bị bắt (49 mutant A1–A3 + 18 mutant A6), sau khi vá hai lỗ hổng test do lần chạy đầu tìm ra (`wait` không thật sự chờ, trần log trùng biên 4096)
- [x] A4 image ([loopbox 05](docs/loopbox/05-images.md)): Boxfile không có `RUN` (FROM/COPY/ENV/USER/WORKDIR/ENTRYPOINT), SHA-256 và ustar tự viết, tar chuẩn tắc (sắp xếp, uid 0, mtime 0, mode 0755/0644) nên cùng nguồn ra cùng digest, hash của manifest và mọi layer được kiểm lại mỗi lần chạy, tar thù địch bị từ chối lúc `import` (symlink rồi ghi xuyên qua, `..`, đường dẫn tuyệt đối, thiết bị, hard link), overlayfs mount trong namespace của container nên host không bao giờ thấy mount. 5 test + 13 unit test (79 test toàn loopbox); mutation 83/83 bị bắt (16 mutant mới), sau khi vá một lỗ hổng test (bit bị lật trước lần giải nén đầu nên chưa chứng minh được việc kiểm hash mỗi lần chạy) và một lỗi của runner (cargo 1.100 đổi chỗ fingerprint, runner chạy binary cũ; giờ build sạch từng mutant)
- [x] A5 mạng ([loopbox 06](docs/loopbox/06-network.md)): client rtnetlink tự viết (tạo bridge, cặp veth lồng `VETH_INFO_PEER`, địa chỉ, route), init tự kéo đầu veth vào namespace của nó qua một socket netlink mở trước `unshare` (`IFLA_NET_NS_FD`, không cần bắt tay với host), lease có khóa theo từng network namespace và được thu hồi khi veth đã mất, publish port bằng proxy TCP một tiến trình có half-close. Test chạy trong network namespace riêng nên không đụng mạng của máy. Hai container gọi nhau qua bridge, host gọi vào qua port publish, 1000 container không rò veth hay lease, lease của monitor bị `kill -9` được cấp lại. 4 test + 9 unit test (92 test toàn loopbox); mutation 11/12 bị bắt, mutant còn lại (proxy giữ descriptor thừa hưởng) được phân tích là tương đương với thứ tự gọi hiện tại và ghi rõ trong tài liệu
- [x] B1 API server ([loopkube 01](docs/loopkube/01-api-server.md)): Go chỉ dùng thư viện chuẩn, client pgwire tự viết (SCRAM-SHA-256 có kiểm chữ ký server, từ chối trust/MD5/cleartext, TLS qua loopdb-tls từ chối dữ liệu chèn sau `'S'`, extended query). Bộ đếm `resourceVersion`, object và event ghi trong cùng một giao dịch bắt đầu bằng lệnh ghi, nên writer duy nhất của loopdb tuần tự hóa mọi lần ghi mà không có `40001`. Hai PUT cùng version → đúng một `409`; watch qua 10.000 lần ghi của 4 writer không mất, không lặp; kill -9 API server → watch đi tiếp không mất (event nằm trong DB, tốt hơn `410` kế hoạch dự kiến), compact → `410` → list lại hội tụ; loopdb chết → `503`, không trả dữ liệu cũ; tài khoản API nhận `42501` khi vượt quyền. 30 test (29 chạy với loopdb thật), `-race` trong CI; mutation 48/48 bị bắt sau khi thêm test cho 7 lỗ hổng mà lần chạy đầu tìm ra (khoảng key của list, lọc theo loại, watcher tụt quá một batch, dữ liệu chèn sau `'S'`…)
- [x] B2 node agent ([loopkube 02](docs/loopkube/02-node-agent.md)): đăng ký Node và gia hạn lease, vòng reconcile pod gán cho node ↔ container `lk-<uid>` của loopbox, restart theo `restartPolicy` với backoff gấp đôi có trần và reset, OOM, probe TCP và exec, readiness. Bearer token (file chỉ chứa SHA-256) với danh tính `admin`/`node:<tên>`, NodeRestriction kiểm trên pod đã lưu, trong giao dịch ghi, trước khi so version. Backoff đo được 217/423/826/1629/1632 ms (base 200 ms, trần 1600 ms); kill -9 agent trên loopbox thật → `init_pid` giữ nguyên, agent mới nhận lại, không tạo trùng; node A ghi status pod của B → `403`, kể cả khi nói dối `nodeName`. Job CI mới chạy agent với loopbox thật dưới root. Mutation 37/38 + 1 tương đương, sau khi sửa 6 lỗ hổng test và một test chập chờn do chính lần sửa gây ra.
- [x] B2b `loopbox exec` ([loopbox 07](docs/loopbox/07-exec.md)): vào container qua pidfd (kiểm cgroup rồi signal 0 để chống pid bị dùng lại), vào cgroup trước rồi `setns(pidfd, …)` một lần, fork; con chịu đúng giới hạn của COMMAND lấy từ `exec.conf` do create ghi (định dạng chặt, có escape, hỏng là từ chối); cha chỉ còn `CAP_KILL`. `loopbox probe` của COMMAND và của exec cho kết quả bằng nhau trên ba cấu hình. Exec probe của node agent chạy trên loopbox thật. Mutation 22/23; mutant còn sống là signal 0, chỉ có tác dụng trong một race không dựng được bằng test. Lần chạy đầu có bốn mutant sống, dẫn tới một test pid bị dùng lại, một test biến môi trường mặc định, và việc xóa đoạn code thừa cho `--net host`
- [x] B3 scheduler ([loopkube 03](docs/loopkube/03-scheduler.md)): lọc theo Ready, cordon, `nodeSelector`, CPU/memory/pids, `maxPods`, lease; chọn node ít tải nhất (LeastAllocated, hòa theo tên); pod không node nào nhận thì `Pending` + `Unschedulable` với lý do kiểu Kubernetes. API server chạy lại đúng luật `api.Fit` trong giao dịch bind, nên scheduler sai hay chậm chỉ tốn một `409`. 100 pod lên 3 node với hai scheduler song song: không node nào quá sức chứa, mỗi pod đúng một sự kiện bind (100 lần `409`: hai bản chọn giống hệt nhau). Danh tính `scheduler` chỉ đọc nodes/pods, bind, và ghi status pod chưa bind. Mutation 34/34, sau khi sửa hai test chập chờn (chạy lại toàn bộ) và thêm test pod đã bind không bị đụng tới
- [x] B4a loopbox `--volume HOST:DIR[:ro]` ([loopbox 08](docs/loopbox/08-volumes.md)): luôn `nosuid,nodev`; đường tới DIR được đi từng thành phần dưới rootfs, mọi symlink bị từ chối (loại lỗi CVE-2021-30465 của runc); nguồn phải là thư mục thật, không phải `/` kể cả qua symlink. Bản đầu mount từ fd `O_PATH` sau `pivot_root` thì kernel trả `EINVAL` (cây mount cũ đã bị gỡ), nên mount trước `pivot_root`. 108 test, mutation 11/11
- [x] B4b controller ([loopkube 04](docs/loopkube/04-controllers.md)): ReplicaSet (thay pod mất hoặc `Failed`, giảm thì xóa pod chưa bind → chưa Ready → mới nhất), StatefulSet (`db-0..n`, tạo theo thứ tự chờ Ready, volume `data-<set>-<i>` trên node, ghim node theo **tên** qua `loopkube/node-name` nên nhãn giả không lấy được pod), node lifecycle (lease hết → `NotReady` → sau `evict-after` dời pod stateless, **không** dời pod StatefulSet: tránh split brain), garbage collection. Xóa luôn kèm `resourceVersion`; đọc lại owner/node trước khi xóa. Agent không khởi động pod có volume khi còn container mồ côi chưa xóa được. Trên loopbox thật với 2 agent: `kill -9` agent của node có `db-0` → web sang node kia, `db-0` chờ; theo dõi cả hai node suốt test, không lúc nào có hai `db-0` chạy; `db-0` tạo lại thấy dữ liệu cũ. Mutation 45/48 (3 tương đương), sau khi thêm 8 test cho các mutant sống ở lần đầu
- [x] B5a loopbox `--volume` nhận cả một file thường (cho `/etc/hosts` của pod): đi từng thành phần như B4a, thành phần cuối phải là file hoặc chưa có, từ chối symlink, thiết bị, socket, FIFO; host ghi đè tại chỗ thì container đang chạy thấy (bind mount giữ inode). 110 test, mutation 16/16
- [x] B5b Service và Secret ([loopkube 05](docs/loopkube/05-services-secrets.md)): endpoints controller (pod khớp nhãn, đã bind, Ready, có IP); proxy userspace trong mỗi agent ở `10.88.0.1:<port>`, vòng tròn, bỏ endpoint không trả lời, chỉ dùng endpoint cùng node (các node chung subnet pod, chưa có route); port Service duy nhất trong cụm, kiểm trong giao dịch ghi; `/etc/hosts` của pod ghi tại chỗ khi có Service mới; hostname là tên pod. Secret: node chỉ `get` được secret mà pod trên chính nó dùng (luật Node authorizer), agent chỉ ghi vào tmpfs (`statfs`), file 0444 mount chỉ đọc, xóa cùng container, `flock` chặn hai agent dùng chung pod root. Trên loopbox thật với mạng bridge trong `unshare -n`: pod hết Ready thì proxy ngừng gửi trong 37–332 ms (chu kỳ probe 1 s); giá trị secret ngẫu nhiên không có trong `cmdline`/`environ` của mọi tiến trình, log hay state. Mutation 54/54, sau khi thêm 7 test và xóa một điều kiện thừa
- [x] B6 Bảo mật control plane ([loopkube 06](docs/loopkube/06-control-plane-security.md)): `loopkube-apiserver init` tạo CA riêng của cụm (ECDSA P-256, path length 0), chứng chỉ API server chỉ `ServerAuth` cho đúng các `--san`, một token 256 bit cho mỗi danh tính (file `tokens` chỉ chứa SHA-256), ghi `O_EXCL` mode 0600 ngay khi tạo, không bao giờ ghi đè; `serve` chỉ TLS 1.3, HTTP thường chỉ trên loopback với `--insecure-http`; mọi thành phần và `loopctl` tạo client qua `client.Load` (chỉ tin CA của cụm, không gửi token qua HTTP ra mạng, token file phải 0600). `loopctl` apply/get/delete với manifest JSON, che giá trị secret trừ khi `--reveal`. Binary thật qua TLS: không token → `401`, token node gọi `bind` → `403`, TLS 1.2 → không bắt tay được; e2e hai agent trên loopbox chạy qua TLS. Mutation 34/34 + 7/7 mutant quyền file trên Linux, sau khi thêm 3 test
- [x] C1 Ledgerline trên loopkube ([ops 01](docs/ops/01-ledgerline-on-loopkube.md)): image `FROM scratch` (binary + thư viện theo `ldd`; JRE 117M dựng bằng jdeps + jlink + `jdk.crypto.ec`), manifest theo bước 10 data → 20 migrate → 30 fund → 40 app → 50 report; loopdb-tls giám sát loopdb trong cùng container (`Pdeathsig` trên luồng bị khóa, mã thoát của con, `--backend-wait` để readiness nghĩa là DB sẵn sàng), mọi kết nối DB `verify-full`; secret sinh trên tmpfs, vào pod qua volume, ledger đọc `PGPASSWORD_FILE`. CI dưới root: 2 worker settle 2000 execution seed 42 → `TRADE=2000`, `invariants: OK`, cổng chữ rõ 5433 không với tới từ node, mật khẩu không có trong `cmdline`/`environ` của 180 tiến trình, không sót cgroup/tiến trình/mount. Gateway không lên (chỉ nói Kafka); `ledger publish` thay
- [x] C2 Chaos trên loopkube ([ops 02](docs/ops/02-chaos-on-loopkube.md)): `demo.sh` với `CHAOS_SEED` chạy các vòng sáu loại sự cố trong lúc 2 worker settle 3000 execution: xóa pod, `kill -9` trong container (tìm qua `cgroup.procs`), OOM (hạ `memory.max`), `kill -9` agent, mất cả node (agent + `cgroup.kill` mọi container, quá `lease-grace` + `evict-after`), `kill -9` API server hoặc loopdb của control plane; vòng giám sát 100 ms đánh trượt nếu có lúc hai `loopdb-server`/`loopmq-broker` cùng chạy. CI seed 1, 18 sự cố trong 92 s: `TRADE=3000 REJECTED=0`, `invariants: OK`, không bao giờ hai writer, cùng seed cho cùng lịch. Lần chạy đầu tìm ra pod trần (publisher) bị dời mất khi node mất → thêm **Job** cho loopkube (mutation 15/15) và mọi bước chạy một lần thành Job. `ledger publish` gửi lại cùng bản ghi tới khi có ACK, `--rate`, `--give-up-after`

### Sau giai đoạn 6: query engine cho loopdb 🟡

Lộ trình: M1 thống kê → M2 cost model → M3 hash join, merge join → M4 thứ tự join bằng quy hoạch động → M5 viết lại truy vấn → M6 thực thi theo vector → M7 một phần TPC-H.

- [x] M1 thống kê và số dòng ước lượng ([loopdb 16](docs/loopdb/16-statistics.md)): `ANALYZE [bảng]` quét một lần, đếm chính xác số dòng và tỉ lệ NULL, giữ mẫu 30.000 dòng bằng reservoir sampling (hạt giống cố định nên lặp lại được); theo từng cột: số giá trị khác nhau (Duj1 của Haas–Stokes, như PostgreSQL), tối đa 100 MCV, histogram equi-depth 100 bucket trên phần còn lại. Ước lượng theo `selfuncs.c` của PostgreSQL: khoảng trên một cột không nhân hai tỉ lệ, join theo `max(ndv)`, tra cứu duy nhất tối đa 1 dòng, mặc định của PostgreSQL khi chưa analyze. `EXPLAIN` in `(rows=N)` trên mọi node. Thống kê nằm trong catalog, chia chunk 1 KiB (một cell B+tree tối đa khoảng 2 KiB), theo giao dịch, đi cùng `DROP TABLE`, giải mã từ chối byte thừa; chỉ chủ bảng `ANALYZE` được. Bảng 20.000 dòng có lệch: trung vị q-error 27,4 → 1,00 trên 14 điều kiện (tệ nhất 2,0 ở giá trị hiếm khoảng 12 dòng); bảng 60.000 dòng được lấy mẫu: trung vị 1,00. Planner chưa dùng ước lượng (M2). Test tìm ra một lỗi của chính bộ ước lượng (điều kiện vừa là index vừa là filter bị đếm hai lần: 20 thay vì 20.000 dòng) và một lỗi cũ của `EXPLAIN` (tên khóa sort sau `GROUP BY`). Mutation 39/39, sau khi thêm 10 test cho các mutant sống ở lần đầu (29/40) và xóa một nhánh code tương đương với công thức Duj1
- [x] M2 cost model ([loopdb 17](docs/loopdb/17-cost-model.md)): mỗi node có chi phí khởi động và tổng như `costsize.c` của PostgreSQL, `EXPLAIN` in `(cost=S..T rows=N)`. Đơn vị là một dòng full scan trong cache; hằng số đo bằng `examples/cost_calibrate.rs` trên Linux (dòng index phụ 9,3 đơn vị, trang không có trong cache 160–170). Bảng lớn hơn cache thì chỗ giao nhau index/full scan dịch từ ~10% xuống ~2%. Planner chọn đường truy cập theo chi phí cho SELECT, UPDATE, DELETE; `ORDER BY ... LIMIT` đọc theo index và dừng sớm, có xét bẫy NULL (index đặt NULL đầu, ORDER BY đặt cuối). `SET enable_seqscan/indexscan/sort`. Thống kê v2 thêm số trang lá, vẫn đọc v1. Sweep 32 ô (4 cỡ bảng, 2 cỡ cache, 0,1–50%): planner chọn plan nhanh hơn ở 29 ô, 3 ô còn lại là gần hòa ở chỗ giao nhau (chậm hơn tối đa 28%); planner theo luật cũ chậm hơn 20× ở 50% với cache nhỏ. Đo HEAD với bản mới cho thấy lập plan làm range ngắn chậm từ 6 lên 35 µs (đọc và giải mã thống kê mỗi plan); sửa bằng bỏ qua thống kê khi một plan thắng chắc, và cache theo dấu hash mà `ANALYZE` ghi: về lại 5,6 µs. Mutation 37/37 (lần đầu 22/40: test quyết định không thấy công thức sai khi plan không đổi; thêm test so `EXPLAIN` với công thức viết lại, xóa hai nhánh tương đương), một mutant tương đương được ghi lại
- [x] M3 hash join và merge join ([loopdb 18](docs/loopdb/18-join-methods.md)): cả hai nằm trong executor đệ quy cũ, chỉ đổi chỗ lấy dòng ứng viên; mọi ứng viên vẫn được kiểm toàn bộ điều kiện, nên khóa chỉ cần không bỏ sót (cùng kiểu, NULL không khớp). Bảng băm chỉ giữ hash 64 bit và các dòng trong một vector sắp theo hash, hạt giống `RandomState` mỗi câu lệnh (chống HashDoS); đo trước/sau: dựng 4,7 → 1,2 đơn vị một dòng (50.000 dòng), 6,9 → 3,1 (200.000). Merge join dựa vào thứ tự của bảng đầu (không cách join nào đảo thứ tự phía ngoài), có "interesting orders" kiểu System R, nhóm `start..end` cho khóa lặp, lỗi `XX000` thay vì kết quả thiếu nếu đầu vào sai thứ tự. `SET enable_nestloop/hashjoin/mergejoin`. Tìm kiếm của planner: bản đầu đổi từng tầng một và kẹt (merge cần đổi hai tầng cùng lúc); giờ duyệt mọi đường của bảng đầu và chọn độc lập từng bảng sau, chính xác khi thứ tự join cố định. Sweep 200.000 × 20.000 dòng: nested loop ở 10–1.000 dòng ngoài (thắng hơn 100×), merge ở 200.000 (nhanh hơn nested loop 3×), gần hòa ở 10.000. SQLite diff thêm 5 dạng join, `ANALYZE` và `SET` ngẫu nhiên, đếm cách join đã chạy (`--require-all-joins` trong CI): 4.531 câu khớp, mỗi cách chạy ít nhất 92 lần. Mutation 28/28 (lần đầu 27/28: merge trên cột cố định bởi `=` chỉ đổi plan, cần kiểm tra plan)
- [x] M4 thứ tự join bằng quy hoạch động ([loopdb 19](docs/loopdb/19-join-order.md)): dòng kết hợp giữ bố cục của `FROM` (mỗi tầng ghi vào khoảng cột của bảng nó), nên đổi thứ tự không phải viết lại biểu thức nào. Dãy INNER JOIN đầu (tối đa 8 bảng, `SET join_collapse_limit`) gom `ON` và `WHERE` vào một tập, mỗi điều kiện kiểm ở bước sớm nhất có đủ bảng; LEFT JOIN và sau đó giữ thứ tự viết. DP trên tập con kiểu System R, cây trái sâu, chạy cho mỗi (bảng đầu, đường truy cập) vì thứ tự cho merge chỉ đến từ bảng đầu; chính xác vì số dòng của một tập không phụ thuộc thứ tự, chi phí cộng theo bước và mục tiêu dưới LIMIT tuyến tính. Chi phí mỗi cách join tuyến tính theo số dòng ngoài, nên tính một lần cho mỗi (bảng, tập điều kiện): lập kế hoạch 8 bảng 8,57 → 1,28 ms (Windows), 0,47–0,76 ms (Linux). Câu viết xấu nhanh hơn 8–14× (Linux, 100.000 orders: 227,69 → 21,17 ms). Lỗi tìm được: EXPLAIN đặt tên cột theo thứ tự join thay vì offset. Test vét cạn mọi hoán vị: plan chọn luôn bằng hoán vị rẻ nhất (30/30). SQLite diff thêm 3 dạng viết xấu và đếm câu bị đổi thứ tự: 4.593 câu khớp, 875 câu đổi thứ tự. Mutation 17/17 (lần đầu 12/17: bỏ điều kiện hằng cho kết quả sai mà không test nào thấy; ba mutant chỉ làm plan tệ hơn, cần test so với vét cạn)

### Sau giai đoạn 6: Linux kernel 🟡

Lộ trình: K1 char device → K2 sau.

- [x] K1 `/dev/loopq` ([kernel 01](docs/kernel/01-loopq-char-device.md)): kernel module (misc device) giữ một hàng đợi thông điệp FIFO cho cả hệ thống, mỗi thông điệp 1–4096 byte, giữ nguyên ranh giới. Đọc/ghi chặn và `O_NONBLOCK` trên một mutex và hai wait queue (ngắt được bằng signal), `poll`/epoll, ioctl `STATS` và `PURGE` (cần `CAP_SYS_ADMIN`, lệnh lạ → `ENOTTY`), cấp phát tính vào memory cgroup của người ghi, `copy_to_user` lỗi thì thông điệp vẫn còn, `.owner` chặn `rmmod` khi file đang mở. Không bao giờ nạp vào kernel của máy build: CI build Linux 6.12 (kiểm SHA-256) bản debug với KASAN, lockdep, kmemleak, MEMCG, khởi động trong QEMU với initramfs busybox, chạy 12 test (thứ tự, kích thước, đánh thức, signal, `EFAULT`, capability, epoll giữa hai tiến trình, 4 writer × 4 reader × 80.000 thông điệp đúng một lần) cộng `rmmod` khi file đang mở, memcg, nạp/gỡ 50 lần, kmemleak và log kernel sạch. `checkpatch --strict` sạch. Mutation 28/28 (KASAN, lockdep, kmemleak và test bắt từng mutant), sau khi sửa test memcg: lần đầu 27/28, ngưỡng 200 KB nằm trong nhiễu của lô tính tiền memcg (bỏ `__GFP_ACCOUNT` vẫn qua), giờ 16 MiB thông điệp: 33,8 MB với cờ, 0,28 MB không có

## Nhật ký

| Ngày | Việc |
|---|---|
| 2026-12-27 | kernel K1: module `/dev/loopq`, test trong QEMU với kernel debug (KASAN, lockdep, kmemleak), job CI `kernel / loopq in QEMU`, docs kernel 01 |
| 2026-12-27 | loopdb M1: `ANALYZE`, thống kê (mẫu, ndv, MCV, histogram), số dòng ước lượng trong `EXPLAIN`, docs loopdb 16 |
| 2026-12-29 | loopdb M2: cost model, `EXPLAIN (cost=..)`, `SET enable_*`, thống kê v2, cache thống kê theo dấu, docs loopdb 17 |
| 2026-12-30 | loopdb M3: hash join, merge join, `SET enable_nestloop/hashjoin/mergejoin`, SQLite diff với mọi cách join, docs loopdb 18 |
| 2026-12-30 | loopdb M4: thứ tự join bằng quy hoạch động trên tập con, `SET join_collapse_limit`, test vét cạn mọi hoán vị, SQLite diff với câu viết xấu, docs loopdb 19 |
| 2026-12-02 | Tạo monorepo; nhập exchange và loopmq bằng `git subtree` |
| 2026-12-02 | loopdb giai đoạn 1: code, 15 test, crash harness, 6 tài liệu loopdb và 4 tài liệu OS |
| 2026-12-02 | loopdb giai đoạn 2: SQL + giao thức PostgreSQL, JDBC chạy được, differential test với SQLite, tối ưu B+tree, docs 07–08 |
| 2026-12-12 | Giai đoạn 5 (phần 13): TLS cho loopdb bằng sidecar Go `loopdb-tls`, psql và pgjdbc qua `verify-full`, docs loopdb 15 |
| 2026-12-12 | Giai đoạn 5 (phần 12): ledger đăng nhập loopdb bằng SCRAM với quyền tối thiểu, contract quyền trên loopdb và PostgreSQL, chaos test có đăng nhập, docs ledger 04 |
| 2026-12-11 | Giai đoạn 5 (phần 11): loopdb xử lý panic khi đang giữ khóa (dừng hẳn thay vì sống dở), docs loopdb 14 |
| 2026-12-11 | Giai đoạn 5 (phần 10): phân quyền theo user cho loopdb (owner, GRANT/REVOKE, superuser), test với psql thật, docs loopdb 13 |
| 2026-12-10 | Giai đoạn 5 (phần 9): mô phỏng mất điện cho loopmq, sửa bảy lỗi lưu trữ, docs loopmq 03 |
| 2026-12-10 | Giai đoạn 5 (phần 8): mô phỏng mất điện cho outbox gateway, sửa bốn lỗi về độ bền, docs exchange 01 §9 |
| 2026-12-10 | Giai đoạn 5 (phần 7): đăng nhập SCRAM-SHA-256 cho loopdb, `loopdb-passwd`, test với psql thật, docs loopdb 12 |
| 2026-12-10 | Giai đoạn 5 (phần 6): group commit cho loopdb, sửa thứ tự fsync khi khôi phục, snapshot lấy ở câu lệnh đầu, docs loopdb 11 |
| 2026-12-08 | Giai đoạn 5 (phần 5): fuzz loopdb, sửa tràn stack do biểu thức lồng sâu và panic do số phần tử âm trong giao thức, docs loopdb 10 |
| 2026-12-08 | Giai đoạn 5 (phần 4): mô phỏng mất điện cho loopdb (trace I/O + dựng lại đĩa), docs loopdb 09 |
| 2026-12-08 | Giai đoạn 5 (phần 3): demo sống exchange → ledger trong CI; sửa lz4 thiếu và executionId lặp sau restart; design doc một trang |
| 2026-12-03 | Giai đoạn 5 (phần 2): outbox gateway exchange, IT với Redpanda, test gateway vào CI, docs exchange 01 |
| 2026-12-03 | Giai đoạn 5 (phần 1): chaos test kill -9 ba tiến trình, worker tự phục hồi, docs ledger 03 |
| 2026-12-03 | Giai đoạn 4: loopmq event loop + group commit + watermark + long-poll, bench, TSan CI, docs loopmq 02 và OS 06; lần đầu chạy test Kafka/PostgreSQL thật (Docker Desktop) |
| 2026-12-03 | Giai đoạn 3: module `ledger/` (sổ cái kép JDBC, EventBus 3 adapter, settlement worker), sửa 2 lỗi + thêm OffsetFetch/broker cho loopmq, job CI `ledger`, docs ledger 01–02, loopmq 01, OS 05 |
