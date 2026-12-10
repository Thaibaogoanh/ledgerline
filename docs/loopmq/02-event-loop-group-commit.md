# loopmq 02: Event loop, group commit, watermark bền và long-poll (giai đoạn 4)

[Mục lục tài liệu](../README.md) · [loopmq 01](01-integration-changes.md) · [OS 03: epoll, io_uring, IOCP](../os/03-epoll-and-io-models.md) · [OS 02: page cache và fsync](../os/02-page-cache-and-fsync.md) · [OS 06: bên trong event loop](../os/06-event-loop-internals.md)

Giai đoạn 3 để lại broker kiểu **mỗi kết nối một thread**, fsync **từng request**, và consumer phải **hỏi liên tục rồi ngủ** khi chưa có dữ liệu. Giai đoạn 4 đổi cả ba:

| | Giai đoạn 3 | Giai đoạn 4 |
|---|---|---|
| Mạng | 1 thread cho mỗi kết nối, block trong `recv` | **1 thread event loop** (epoll trên Linux, WSAPoll trên Windows) cho mọi socket |
| Độ bền của Produce | fsync trong `Append`, giữ khóa partition → các producer xếp hàng, mỗi người một fsync | **Group commit**: thread lưu trữ fsync **một lần** cho mọi bản ghi đã `write`; mọi ACK chờ lần fsync đó |
| Consumer thấy gì | bản ghi ngay sau `write` + fsync (fsync trong khóa) | chỉ offset dưới **watermark bền** (= đã fsync) |
| Fetch khi chưa có dữ liệu | trả 0 bản ghi ngay; client ngủ 1→50 ms rồi hỏi lại | **long-poll**: broker giữ request (một mục trong map + một timer), trả ngay khi có dữ liệu bền |
| Commit offset | mỗi commit ghi lại file + fsync, trên thread của kết nối | gom mọi commit đang chờ vào **một** lần ghi file trên thread lưu trữ |

Kết quả đo (laptop Windows, `fsync=every`, 3 lần chạy, xem §8): **16 producer đồng thời: ~1.400 → ~6.500 bản ghi bền/giây (×4,6); 64 producer: ~1.350 → ~8.000–9.250 (×6), p99 ACK 190–220 ms → 14–25 ms**. Consumer nhận bản ghi sau khoảng **1,2–1,4 ms** kể từ lúc publish (gần bằng thời gian một fsync), so với 22–26 ms ở giai đoạn 3.

## 1. Hai thread, ai làm gì

```
                     ┌──────────────────────── loop thread ───────────────────────┐
 client sockets ───► │ Poller::Wait (epoll_wait / WSAPoll, timeout = timer sớm nhất)│
                     │   listen socket → accept tới EAGAIN                          │
                     │   socket client → recv vào buffer, cắt frame, xử lý request  │
                     │   wake fd       → chạy các task do thread khác Post() tới    │
                     │   timer tới hạn → trả lời Fetch long-poll hết giờ            │
                     └───────┬──────────────────────────────────────────▲──────────┘
                             │ RequestSync(partition), commit offset     │ Post(kết quả)
                             ▼                                           │
                     ┌──────────────────── storage thread ──────────────┴──────────┐
                     │ chờ condition variable                                       │
                     │ lấy HẾT việc đang chờ: partition bẩn + commit offset          │
                     │ mỗi partition: PartitionLog::Sync() = 1 fsync                 │
                     │ offset: StateStore::SaveOffsets(tất cả) = 1 lần ghi + fsync   │
                     └──────────────────────────────────────────────────────────────┘
```

Quy tắc vàng của event loop ([OS 03 §3](../os/03-epoll-and-io-models.md#3-epoll-linux)) là **không làm việc chặn trong loop**. fsync mất từ 0,3 ms (SSD laptop) tới 2,5 ms (đĩa ảo WSL2) hoặc hơn 10 ms (HDD, đĩa mạng), nên nó phải nằm ở thread khác. Việc còn lại trong loop đều nhanh: `write()` vào page cache, đọc segment (thường trúng page cache), serialize.

Code: [tcp_server.cpp](../../loopmq/src/network/tcp_server.cpp), [poller.cpp](../../loopmq/src/network/poller.cpp), [broker.cpp](../../loopmq/src/broker/broker.cpp).

## 2. Luồng Produce và group commit

```
producer A ─ Produce ─►  loop: AppendBatch → write() vào page cache (vài µs)
                               acks.push({A, last_offset=41}); RequestSync(p)
producer B ─ Produce ─►  loop: AppendBatch → offset 42; acks.push({B, 42})   (sync đã xếp hàng: không xếp thêm)
producer C ─ Produce ─►  loop: offset 43; acks.push({C, 43})
                                          storage: Sync(): khóa, chụp target=44, nhả khóa
                                                   fsync(fd)  ← 1 lần cho 41, 42, 43
                                                   Post(durable_end=44)
                         loop: OnSynced: visible_end = 44
                               gửi ACK A, B, C; đánh thức Fetch đang chờ
                               còn ACK chưa phủ? → RequestSync lần nữa
```

**Group commit tự nhiên** (không có "linger"): thread lưu trữ fsync ngay khi có việc, và **trong lúc** nó fsync, các producer mới vẫn được `write` và xếp ACK. Lần fsync kế tiếp phủ hết số đó. Tải càng cao, mỗi fsync gánh càng nhiều request. PostgreSQL (`commit_delay=0`), InnoDB (binlog group commit) và Kafka/Redpanda (fsync theo batch) đều dùng ý này.

Đo được trong test `broker_group_commit_many_producers_share_fsyncs`: **320 request → 40 fsync** (8 request mỗi fsync).

### `PartitionLog::Sync()`: fsync ngoài khóa

```cpp
{ lock;  target = NextOffset();  handle = active_segment->SyncRef(); }   // shared_ptr
handle->Sync();                       // fsync KHÔNG giữ khóa: producer vẫn append song song
{ lock;  synced_end = max(synced_end, target); }
```

- Mọi byte của offset `< target` đã được `write()` xuống OS **trước khi** `NextOffset` tăng (Segment::Append ghi xong rồi mới tăng). Vì vậy một fsync trên handle chụp lúc đó phủ đủ.
- Handle là `shared_ptr<DiskFile>`. Nếu loop **roll** segment (đóng file cũ) đúng lúc thread lưu trữ đang fsync, fd chỉ bị đóng khi người giữ cuối cùng nhả ra. Nhờ vậy không có chuyện fsync một số fd đã bị cấp lại cho file khác (lỗi tái dùng fd, [OS 05 §2](../os/05-atomic-replace-and-socket-teardown.md#2-đóng-socket-close-shutdown-fin-rst)).
- Roll fsync segment cũ trước khi tạo segment mới, và dừng partition nếu fsync đó lỗi, nên `target` của segment mới không bỏ sót dữ liệu segment cũ. Bản đầu bỏ qua lỗi này, xem [loopmq 03](03-power-loss.md#3-các-lỗi-trong-bản-cũ). (Cái giá: fsync lúc roll chạy trên loop, mỗi 64 MiB một lần. Chấp nhận được, ghi lại để biết.)
- **fsync lỗi thì không thử lại.** Kernel có thể đã bỏ trang bẩn và xóa cờ lỗi, nên lần fsync sau "thành công" giả (vụ fsyncgate của PostgreSQL, 2018; xem [OS 02](../os/02-page-cache-and-fsync.md)). Partition chuyển sang chỉ-đọc, và mọi ACK đang chờ nhận `InternalError`.

### Ablation: event loop mà không group commit

`loopmq-broker --group-commit off` fsync ngay trong `Append`, trên loop thread. Số đo (§8) cho thấy **event loop một mình không làm Produce nhanh hơn**: 16 kết nối đạt ~1.100–1.300/s, ngang giai đoạn 3. Ở giai đoạn 3, fsync cũng bị tuần tự hóa vì nằm trong khóa partition. Phần tăng ×5 là nhờ **gom fsync**. Đây là câu trả lời tốt khi được hỏi "epoll có làm broker nhanh hơn không": epoll giúp số kết nối và bộ nhớ (không cần một stack 1 MiB cho mỗi kết nối), còn throughput của dữ liệu bền là chuyện của đĩa.

## 3. Watermark bền: consumer không đọc thứ chưa chắc chắn

Group commit tạo ra một khoảng "đã `write` nhưng chưa fsync". Nếu Fetch đọc thẳng file, consumer có thể nhận một bản ghi mà sau khi mất điện **không còn tồn tại**, trong khi producer chưa bao giờ nhận ACK của nó:

```
t0  producer gửi X → loop write() X (offset 7) → chờ fsync
t1  consumer Fetch → đọc thấy X → sổ cái ghi sổ X
t2  mất điện trước fsync → khởi động lại: log kết thúc ở offset 6
t3  producer không có ACK → gửi lại X → X nằm ở offset 7 lần nữa (ở đây vô hại nhờ idempotency)
    nhưng nếu producer bỏ cuộc thì sổ cái chứa một giao dịch không tồn tại trong log
```

Vì vậy mỗi partition có `visible_end`, và Fetch chỉ trả offset `< visible_end`:

| Chính sách | `visible_end` tăng khi | ACK gửi khi |
|---|---|---|
| `every` + group commit | thread lưu trữ báo fsync xong | cùng lúc đó |
| `every`, `--group-commit off` | ngay sau Append (Append đã fsync) | ngay |
| `flush` | ngay sau Append; fsync chạy nền | ngay (mất điện có thể mất bản đã ACK) |
| `never` | ngay sau Append | ngay |

Kafka gọi đây là **high watermark**. Ở Kafka nó là offset mà mọi replica trong ISR đã có (độ bền nhờ **nhân bản**, không nhờ fsync). loopmq một node nên độ bền nhờ fsync. Ý tưởng giống nhau: **consumer chỉ thấy cái đã cam kết**.

Test `broker_consumer_never_sees_records_before_fsync` làm chậm fsync 400 ms bằng cờ test `debug_sync_delay_ms`, rồi kiểm tra Fetch trong khoảng đó trả 0 bản ghi. Mutation bỏ watermark (cho Fetch đọc tới `INT64_MAX`) → test đỏ.

## 4. Long-poll Fetch

Giao thức Fetch v2 thêm `max_wait_ms` ([protocol.hpp](../../loopmq/include/network/protocol.hpp)). v1 giữ nguyên nên client cũ vẫn chạy.

```
HandleFetch:
  offset < visible_end, hoặc max_wait = 0  → trả ngay
  ngược lại → waiter{conn, request, partition, timer}
              timer = AddTimer(min(max_wait, 30 s))     ← không có thread nào ngủ
OnSynced / Produce (flush|never):  visible_end tăng → WakeWaiters(partition) → trả lời
timer tới hạn → OnFetchTimeout → trả 0 bản ghi
```

- Một Fetch "đang chờ" chỉ tốn một mục trong `unordered_map` và một phần tử trong heap timer, khoảng vài chục byte. Ở thiết kế mỗi kết nối một thread, mỗi consumer đang chờ giữ một thread và stack của nó.
- **Timer:** min-heap theo hạn. `CancelTimer` chỉ xóa hàm callback (hủy lười): phần tử trong heap vẫn còn và bị bỏ qua khi tới hạn. Timeout của `epoll_wait` = thời gian tới timer sớm nhất, **làm tròn lên**. Làm tròn xuống thì loop thức dậy sớm 0,4 ms, thấy chưa tới hạn, rồi gọi `epoll_wait(0)` liên tục (quay rỗng).
- Client Java (`LoopMqClient.fetch(..., maxWaitMs)`) giới hạn chờ 10 s, nhỏ hơn hẳn `SO_TIMEOUT` 30 s. Nếu không, một Fetch chờ hợp lệ trông giống broker đã chết. `close()` **không** `synchronized`, để thread khác đóng được socket của một consumer đang chờ 10 s; test `closing_a_consumer_interrupts_its_parked_long_poll` kiểm tra điều này.

## 5. Thứ tự response và backpressure: "mute" kết nối

Một kết nối có **tối đa một request đang xử lý**. Trong lúc đó loop **tắt quan tâm đọc** của socket (`Poller::Modify`). Các frame tiếp theo nằm trong buffer nhận của kernel. Buffer đầy thì cửa sổ TCP về 0 và client tự chậm lại (backpressure đi ngược tới tận client). Khi `Respond` được gọi, loop bật đọc lại và xử lý frame kế tiếp đã có trong buffer.

Vì sao cần: Produce trả lời **sau** fsync, còn Metadata trả lời **ngay**. Nếu xử lý song song, response của Metadata sẽ vượt lên trước, trong khi client (Java và C++) khớp response theo thứ tự và kiểm tra correlation id. Kafka làm giống hệt: processor "mute" channel tới khi response của request trước được gửi.

Test `broker_pipelined_requests_answered_in_order` gửi 20 request (Produce xen Metadata) trong **một** lần `send` rồi kiểm tra correlation id trả về theo đúng thứ tự. Mutation bỏ điều kiện `busy` → test đỏ.

Chi tiết dễ sai: handler có thể trả lời **ngay trong lúc** đang được gọi (Metadata). Nếu `Respond` gọi lại `Dispatch`, ta có đệ quy sâu bằng số frame client gửi dồn. `Dispatch` vì thế là một **vòng lặp**: `Respond` chỉ xóa cờ `busy`, và vòng lặp đang chạy lấy frame tiếp theo.

## 6. Những chi tiết làm event loop đúng

| Chi tiết | Vì sao |
|---|---|
| `ConnId` 64-bit không bao giờ dùng lại, thay vì dùng số fd | Response tới muộn (sau fsync, sau timer) cho một kết nối **đã đóng** không thể rơi vào kết nối mới tình cờ nhận lại cùng số fd. `Respond` tìm không thấy id thì bỏ |
| Đóng kết nối **hoãn tới cuối vòng** (`closing_` → `ReapClosed`) | Không đoạn code nào còn giữ tham chiếu tới `Conn` đã giải phóng (use-after-free) |
| `Poller::Remove` **trước** `close` | epoll theo dõi *open file description*. Nếu fd đã bị `dup`, đóng một bản sao không gỡ nó khỏi epoll ([OS 06 §2](../os/06-event-loop-internals.md)) |
| `send(..., MSG_NOSIGNAL)` | Linux gửi **SIGPIPE** khi ghi vào kết nối bên kia đã đóng; hành động mặc định là **giết process**. Broker giai đoạn 3 cũng có lỗi tiềm ẩn này: một client ngắt đúng lúc là chết cả broker |
| `Post()` kiểm tra `running_` và đánh thức **trong khi giữ khóa**; `Stop()` đặt `running_=false` cũng dưới khóa đó | Nếu không, `Post` từ thread lưu trữ có thể ghi vào fd đánh thức **sau khi** `Stop()` đã đóng nó (và số fd có thể đã thuộc về file khác) |
| Chỉ `Post` đầu tiên kể từ lần loop rút hàng đợi mới tốn syscall đánh thức (`wake_pending_`) | 100 kết quả fsync liền nhau chỉ tốn 1 lần `write(eventfd)` |
| Windows: `SO_EXCLUSIVEADDRUSE` thay `SO_REUSEADDR` | Trên Windows `SO_REUSEADDR` cho process khác chiếm cổng đang nghe ([OS 05 §2](../os/05-atomic-replace-and-socket-teardown.md#time_wait-và-khởi-động-lại-trên-cùng-cổng)) |
| Level-triggered, không dùng `EPOLLET` | Kết hợp với "mute" bằng `EPOLL_CTL_MOD`, level-triggered khó sai hơn: quên đọc hết thì lần sau vẫn được báo. Edge-triggered đòi đọc tới `EAGAIN` mọi lúc, quên một chỗ là kết nối treo vĩnh viễn |

## 7. Phát hiện khi đo: mỗi Fetch mở lại file, Windows quét file mới ghi

Lần đo đầu, long-poll cho độ trễ publish→consumer **~16 ms**, trong khi ACK của producer chỉ **~1,7 ms**. Mà broker gửi cả hai response trong **cùng một** lần `OnSynced`. Cách tìm nguyên nhân:

1. Cùng code trên Linux (container): long-poll 2,5–4,4 ms ≈ một fsync trên đĩa ảo. Vậy lỗi chỉ có trên Windows.
2. `timeBeginPeriod(1)` (độ phân giải timer 1 ms) không đổi gì. Vậy không phải tick 15,6 ms của bộ lập lịch.
3. Bench `fetch` (đọc lại một file **không đổi** 300 lần): ~330 µs. Vậy bản thân đường đọc không chậm.
4. Publish dày (3 ms) thì **ACK của producer cũng lên 11 ms**. Vậy có thứ gì đó chặn **loop thread**, mà trong loop chỉ có Fetch chạm vào file.

`Segment::ReadFrom` mở một `std::ifstream` **mới** cho mỗi Fetch, trên một file **vừa được ghi**. Trên Windows, mở một file vừa thay đổi có thể kích hoạt lượt quét của phần mềm chống virus (Defender quét khi mở). Sửa: mỗi segment giữ một handle đọc mở sẵn (`reader_`), mỗi lần đọc chỉ `clear()` + `seekg`. Sau khi sửa, long-poll còn **1,2–1,8 ms** (≈ ACK), và ACK không còn bị kéo theo.

Mình chỉ kiểm chứng được giả thuyết "Defender" một cách gián tiếp: bỏ thao tác mở file thì độ trễ biến mất. Bài học tổng quát hơn: **trên event loop, mọi syscall chạm filesystem đều đáng ngờ**. `open()` phải đi qua đường dẫn (path walk), kiểm tra quyền, và trên Windows qua cả các filter driver (antivirus, backup, đồng bộ đám mây). Kafka giữ fd của segment luôn mở, và đọc bằng `sendfile`/`mmap` cho index.

## 8. Số đo

**Môi trường:** laptop Windows 11, SSD NVMe, broker và bench cùng máy qua loopback, `--fsync every` (ACK = đã fsync). Mỗi cấu hình chạy 3 lần trên data dir mới; bảng ghi khoảng min–max. Bench: [loopmq-bench](../../loopmq/src/bench_main.cpp), một bản ghi 200 B mỗi request, mỗi kết nối chờ ACK rồi mới gửi tiếp. Kết quả thô: [bench/phase4-windows.txt](../../loopmq/bench/phase4-windows.txt).

| Produce (bản ghi bền/s) | 1 kết nối | 16 kết nối | 64 kết nối |
|---|---|---|---|
| Giai đoạn 3 (thread/kết nối, fsync trong khóa) | 1.197–1.302 | 1.324–1.467 | 1.330–1.376 |
| Giai đoạn 4, `--group-commit off` | 1.158–1.192 | 1.125–1.292 | 1.134–1.300 |
| Giai đoạn 4, group commit | 1.079–1.147 | **5.810–7.321** | **7.972–9.254** |

| p99 ACK | 16 kết nối | 64 kết nối |
|---|---|---|
| Giai đoạn 3 | 18–27 ms | 188–223 ms |
| Giai đoạn 4, group commit | 3,8–6,9 ms | 14–25 ms |

| Publish → consumer (1 bản ghi mỗi 3 ms) | p50 | p99 | Fetch / bản ghi |
|---|---|---|---|
| Giai đoạn 3, hỏi rồi ngủ 1→50 ms | 21,7–25,7 ms | 50–53 ms | 0,47–0,57 |
| Giai đoạn 4, hỏi rồi ngủ | 12,7–13,4 ms | 17–22 ms | 0,39–0,40 |
| Giai đoạn 4, **long-poll** | **1,2–1,4 ms** | 2,5–8,9 ms | 1,00 |

Đọc bảng:

- **1 kết nối: group commit chậm hơn ~8%.** Có thêm hai bước chuyển thread (loop → thread lưu trữ → `Post` → loop), mỗi bước một lần đánh thức. Không có ai để gom chung thì đó là chi phí thuần.
- **p99 ở 64 kết nối giảm ~10 lần.** Ở giai đoạn 3, 64 thread tranh một mutex, và mutex của Windows không công bằng: có thread bị bỏ đói rất lâu. Ở giai đoạn 4, ACK được trả theo thứ tự offset.
- "Fetch / bản ghi" của long-poll = 1,00: mỗi Fetch trả đúng một bản ghi, không có Fetch rỗng. Kiểu hỏi-rồi-ngủ có tỉ lệ < 1 vì nó ngủ đủ lâu để mỗi lần hỏi nhận được nhiều bản ghi. Đổi lại, độ trễ cao gấp ~10 lần.
- Trên Linux (container Docker, đĩa ảo WSL2, fsync ~2,5 ms): long-poll khi rảnh 4,4 ms so với hỏi-rồi-ngủ 19,6 ms, và 1,0 so với 6,5 Fetch mỗi bản ghi.

**So với Redpanda** (cùng client Java qua cổng `EventBus`, cả hai chạy trong container Linux trên cùng máy): xem [§9](#9-so-với-redpanda).

## 9. So với Redpanda

**Cách đo:** cả hai broker chạy trong container Docker trên cùng laptop (cùng VM WSL2, cùng đĩa ảo). Cùng một client Java [BusBench](../../ledger/src/main/java/dev/ledgerline/bench/BusBench.java) đo cả hai qua cổng `EventBus`. Hai bên đều ACK sau khi đã fsync (loopmq `--fsync every`; Redpanda `acks=all`, mặc định không bật write caching). Producer Kafka dùng idempotent, `linger.ms=0`. Chạy xen kẽ 3 lần. Kết quả thô: [bench/phase4-vs-redpanda.txt](../../loopmq/bench/phase4-vs-redpanda.txt).

| | loopmq | Redpanda v24.3.18 |
|---|---|---|
| 16 producer đồng thời, mỗi publish chờ ACK (bản ghi bền/s) | 2.588–2.995 | 1.830–2.160 |
| p50 / p99 ACK | 4,8–5,6 ms / 9,9–12,2 ms | 5,1–5,8 ms / 21,6–30,6 ms |
| publish → poll, 1 bản ghi mỗi 3 ms, p50 | 3,6–4,3 ms | 3,0–3,3 ms |
| publish → poll, p99 | 6,6–16,8 ms | 6,4–8,9 ms |

**Đọc cho đúng:**

- Trên **đúng tải này** (một partition, bản ghi 200 B, mỗi producer gửi đồng bộ từng bản ghi), loopmq nhận nhiều bản ghi bền hơn khoảng 1,3–1,4 lần, p99 ACK thấp hơn khoảng 2 lần. Redpanda giao bản ghi cho consumer nhanh hơn một chút và đều hơn.
- Điều này **không** có nghĩa loopmq nhanh hơn Redpanda. Redpanda chạy cấu hình dev (`--smp 1 --memory 1G --overprovisioned`), không được tinh chỉnh. Mỗi lần ghi nó đi qua Raft (kể cả khi chỉ một node), quản lý transaction, idempotent producer, nén. Nó được thiết kế cho producer **bất đồng bộ** gửi batch lớn, tức là kiểu tải mà phép đo này không dùng tới. loopmq không có những thứ đó, nên đường ghi ngắn hơn.
- Điều nên nói khi phỏng vấn: "Broker tự viết, sau khi có group commit, nằm **cùng bậc** với Redpanda trên một tải đơn giản và bền. Khoảng cách về tính năng (replication, nhiều partition, nén, transaction, nghìn kết nối) thì rất lớn." Ý chính là hiểu được **vì sao** con số như vậy, không phải "thắng".
- Cả hai bên đều bị giới hạn bởi fsync trên đĩa ảo WSL2 (~2,5 ms) và port-forward của Docker Desktop. Chạy trực tiếp trên Windows, loopmq đạt ~5.900/s với cùng client ([§8](#8-số-đo)).

## 10. Kiểm chứng

| Kiểm chứng | Ở đâu |
|---|---|
| 26 test C++ trên MinGW/WSAPoll, g++/epoll, clang + **TSan**, clang + ASan + UBSan | máy dev + container Ubuntu 24.04; CI thêm job `thread` |
| Mutation: bỏ watermark / ACK trước fsync / bỏ `busy` / không đánh thức Fetch chờ → mỗi cái làm ít nhất một test đỏ | chạy tay, ghi ở ROADMAP |
| Java: 15 test `LoopMqEventBusTest` (gồm 2 test long-poll), pipeline settlement trên loopmq | `ledger/` |

TSan với clang 18 trên kernel 6.x **crash ngay khi khởi động**. Lý do: kernel mới để ASLR của mmap dùng 32 bit entropy, nên ánh xạ bộ nhớ có thể rơi vào vùng TSan dành cho shadow memory. Cách chữa: tắt ASLR cho process (`setarch -R`, cần quyền `personality` mà seccomp mặc định của Docker chặn) hoặc hạ `vm.mmap_rnd_bits=28` (CI làm cách này).

## 11. Test list giai đoạn 4

- [x] Fetch v2 mang `max_wait_ms`; v1 ngắn hơn 4 byte và nghĩa là trả ngay
- [x] `PartitionLog::Sync`: 50 append → 1 fsync; gọi lại khi không có gì mới → 0 fsync; Fetch tôn trọng giới hạn `end`
- [x] 8 producer × 40 request, fsync every: mọi ACK có offset riêng, liên tục; số fsync ≤ một nửa số request; khởi động lại đủ 320 bản ghi
- [x] Consumer không thấy bản ghi trước khi fsync xong; ACK không tới trước fsync
- [x] Long-poll: được đánh thức khi có dữ liệu (~150 ms), hết giờ trả rỗng đúng hạn, client ngắt khi đang chờ không làm hỏng broker, `Stop()` trả về khi còn Fetch đang chờ
- [x] 20 request gửi dồn trên một kết nối → response đúng thứ tự; độ dài frame rác chỉ đóng kết nối đó
- [x] 6 kết nối × 30 commit offset → đúng hết, số lần ghi file ≤ số commit, đọc lại sau khởi động đúng
- [x] Java: long-poll giao bản ghi < 40 ms sau ACK; đóng consumer cắt ngang long-poll < 1 s
- [x] So với Redpanda trên cùng máy, cùng client (§9)
- [ ] Nhiều partition và nhiều thread lưu trữ (fsync song song trên nhiều file): giai đoạn 5
- [ ] `sendfile`/zero-copy cho Fetch: chưa làm. Fetch hiện đọc vào bộ nhớ user rồi serialize lại

## Câu hỏi tự kiểm tra

1. Vì sao event loop không làm Produce bền nhanh hơn, còn group commit thì có? Số nào trong §8 chứng minh điều đó?
2. Group commit ở đây không có "linger" (chờ thêm vài ms để gom). Vậy tại sao tải cao vẫn gom được nhiều request vào một fsync? Khi nào nên thêm linger?
3. Vẽ lại kịch bản consumer đọc một bản ghi rồi bản ghi đó "biến mất" sau mất điện. Watermark chặn nó ở đâu? Kafka dùng gì thay fsync để định nghĩa high watermark?
4. Tại sao `PartitionLog::Sync` phải giữ `shared_ptr` tới handle thay vì một `int fd`?
5. Nếu bỏ "mute" kết nối nhưng vẫn giữ cờ `busy`, thứ tự response còn đúng không? Cái gì mất đi?
6. Long-poll 10.000 consumer đang chờ tốn gì ở broker này, và tốn gì ở broker kiểu thread-per-connection?
7. Kể ba cách một `Post()` từ thread khác có thể làm hỏng broker nếu viết sai, và đoạn code nào chặn từng cách.
8. Lần đo đầu cho long-poll 16 ms. Kể lại bốn bước loại trừ để tìm ra nguyên nhân. Bước nào là bằng chứng mạnh nhất?
