# loopdb 11: Group commit: nhiều giao dịch, một lần fsync

[Mục lục tài liệu](../README.md) · [loopdb 03: WAL và khôi phục](03-wal-and-recovery.md) · [loopdb 04: giao dịch và snapshot](04-transactions-and-snapshots.md) · [loopdb 09: mô phỏng mất điện](09-power-loss.md) · [loopmq 02: group commit của broker](../loopmq/02-event-loop-group-commit.md)

Code: [db.rs `wait_durable`, `commit`](../../loopdb/src/db.rs), [wal.rs `append_txn`](../../loopdb/src/wal.rs), [session.rs](../../loopdb/src/sql/session.rs). Test: [group_commit.rs](../../loopdb/tests/group_commit.rs), [power_loss.rs](../../loopdb/tests/power_loss.rs).

## 1. Vấn đề

Trước đây writer giữ slot duy nhất **trong suốt lần fsync**. Phần việc CPU của một giao dịch nhỏ chỉ vài chục µs, còn fsync trên máy đo mất 0,6–2,5 ms. Vì vậy thêm bao nhiêu client thì cả database vẫn chỉ đạt "một fsync, một commit".

Fsync không quan tâm nó ghi bao nhiêu giao dịch. Nếu 10 giao dịch đã nằm trong page cache, một lần fsync làm cả 10 bền.

## 2. Giao thức mới

```
 giữ writer slot                          không giữ slot
┌──────────────────────────────────────┐ ┌─────────────────────────────┐
│ sửa trang → pwrite frame vào WAL     │ │ wait_durable(target)        │ → ACK
│ → mx = frame cuối (writer sau thấy)  │ │   chờ durable.mx ≥ target   │
└──────────────────────────────────────┘ └─────────────────────────────┘
```

`wait_durable` theo kiểu **leader/follower**:

1. `durable.mx ≥ target` → xong.
2. Đang có thread khác fsync → ngủ trên `durable_cv`.
3. Không có ai → tự làm leader: chốt `goal = mx`, **nhả mutex**, fsync, đặt `durable = goal`, đánh thức mọi người.

```
T1  append ─ fsync(goal = T1) ───────────┐ ACK
T2     append ─ ngủ ─────────────────────┤ leader: fsync(goal = T4) ──┐ ACK
T3        append ─ ngủ ──────────────────┤ ngủ ───────────────────────┤ ACK
T4           append ─ ngủ ───────────────┤ ngủ ───────────────────────┤ ACK
```

Không có bộ hẹn giờ để gom (như `commit_delay` của PostgreSQL). Nhóm tiếp theo là những gì được append trong lúc fsync trước đang chạy: tải càng cao thì nhóm càng lớn, còn một client đơn lẻ không phải chờ thêm.

**`goal` phải chốt trước khi fsync bắt đầu.** Frame được ghi trong lúc fsync đang chạy có thể nằm trong lần đó hoặc không; kernel không hứa gì. Những frame ấy phải chờ lần sau.

**Handle riêng cho fsync.** Windows xếp hàng mọi I/O trên cùng một handle đồng bộ, nên fsync trên handle ghi sẽ chặn `pwrite` của writer kế tiếp. `wal_sync` là lần mở file thứ hai. Cả `fdatasync` lẫn `FlushFileBuffers` đều đẩy dữ liệu của **file**, không chỉ của handle.

## 3. Hai mốc thay cho một

| Mốc | Ai dùng | Ý nghĩa |
|---|---|---|
| `State.mx` | writer kế tiếp | giao dịch cuối đã **append** |
| `State.durable` | reader, checkpoint | giao dịch cuối đã **fsync** |

Writer được xây trên dữ liệu chưa bền vì WAL chỉ khôi phục được **tiền tố**: nếu T1 mất thì T2 nằm sau nó cũng mất. T2 lại chỉ ACK khi fsync phủ cả hai, nên không bao giờ có "T2 còn mà T1 mất".

Reader thì không được thấy dữ liệu chưa bền: nó trả kết quả ra ngoài ngay, và thế giới bên ngoài không khôi phục lùi được.

## 4. Những chỗ dễ sai

**Lỗi cũng là thông tin.** T1 chèn `exec:42`, chưa fsync. T2 chèn cùng khóa và nhận `23505 duplicate key`. Client hiểu là "đã xử lý rồi" và bỏ qua. Mất điện lúc này thì T1 biến mất, còn T2 sẽ không bao giờ được chạy lại: mất việc vĩnh viễn. Vì vậy mọi câu lệnh **lỗi** trong giao dịch ghi, cùng với `ROLLBACK`, đều nhả slot rồi chờ dữ liệu đã đọc trở nên bền mới trả lời (`WriteTxn::rollback`).

**Commit rỗng cũng phải chờ.** Giao dịch không sửa gì vẫn có thể đã đọc frame chưa bền của người đi trước.

**Kết quả SELECT bên trong giao dịch ghi là tạm thời** cho tới khi COMMIT trả lời. Đây là khác biệt có chủ ý so với PostgreSQL. Nếu chờ ở từng SELECT thì giao dịch sẽ giữ slot qua một lần fsync và mất luôn lợi ích gom nhóm. Quy tắc cho ứng dụng: đừng gửi gì ra ngoài trước khi COMMIT thành công. Worker của ledger vốn đã làm đúng thứ tự này (commit DB, rồi mới commit offset).

**Write-ahead rule.** Checkpoint chỉ được chép frame ≤ `durable.mx` vào file chính. Commit nào kích hoạt checkpoint thì giữ slot và chờ fsync trước.

**Fsync hỏng làm hỏng cả nhóm.** Leader nhận lỗi I/O, những giao dịch cùng chờ nhận `Poisoned`, và database từ chối ghi tiếp. Không thử lại, vì trên Linux kernel có thể đã đánh dấu trang là sạch sau lần fsync lỗi, và lần sau sẽ "thành công" mà không ghi gì (sự cố *fsyncgate* của PostgreSQL). Giao dịch bị lỗi kiểu này có kết quả **không xác định** cho tới khi mở lại.

**`BEGIN` không còn chụp snapshot.** Trước đây hai client cùng `BEGIN; INSERT…` thì người sau nhận `40001`, dù nó chưa đọc gì. Giờ snapshot được lấy ở câu lệnh đầu tiên chạm dữ liệu, giống PostgreSQL. Giao dịch bắt đầu bằng lệnh ghi chỉ xếp hàng, không xung đột. Giao dịch đã đọc rồi mới ghi vẫn nhận `40001` nếu có người commit xen vào.

## 5. Một lỗi có sẵn trong khôi phục

Tìm ra khi thiết kế phần này, và có từ trước group commit:

1. Process chết **giữa** `pwrite` và `fsync`. Frame chỉ nằm trong page cache.
2. Mở lại: `Wal::open` đọc frame từ page cache, CRC đúng, chấp nhận.
3. Checkpoint chép chúng vào file chính.
4. Mất điện giữa bước 3: file chính có vài trang mới, còn WAL trên đĩa **không có** frame để sửa → hỏng dữ liệu.

Sửa: `Wal::open` fsync WAL sau khi chấp nhận frame, trước khi bất cứ thứ gì chạm vào file chính. Test: `recovery_syncs_the_wal_before_touching_the_main_file`.

## 6. Kiểm chứng

`trace::set_sync_hook` giữ một lần fsync ở trạng thái "đang chạy" hoặc làm nó lỗi, nên thứ tự xen kẽ được **ép** xảy ra thay vì trông vào may rủi.

Mô phỏng mất điện có thêm bản 6 writer + 1 reader. Reader cũng đánh dấu mọi giá trị nó **nhìn thấy**: thứ gì đã cho ai xem thì phải sống sót, không chỉ thứ đã ACK. Op `Sync` trong trace giờ ghi `covers`, tức chỉ những thao tác xảy ra trước khi fsync **bắt đầu** mới được coi là bền. Một lần chạy: 41 commit trong 15 fsync, 865 trạng thái đĩa, tất cả khôi phục đúng.

| Mutation | Test đỏ |
|---|---|
| Reader dùng `mx` thay vì `durable` | share, fail, power-loss nhóm |
| Chốt `goal` sau fsync | share, power-loss nhóm |
| Commit không chờ fsync | 5 test |
| Checkpoint bỏ qua `durable` | checkpoint, power-loss nhóm |
| `rollback` không chờ | duplicate-key |
| Khôi phục không fsync WAL | recovery |
| Quên trạng thái "fsync đã lỗi" | fail |

Crash harness giờ chạy 4 writer: 50 lần kill, 34.347 giao dịch đã ACK, 0 mất, 0 dở dang, không có lỗ hổng trong thứ tự commit.

## 7. Số đo

Mỗi thread lặp: begin, chèn một dòng 100 byte, commit bền. Laptop Windows 11, NTFS. Bản cũ và bản mới chạy **xen kẽ**, 12 lượt × 2 giây mỗi cấu hình; bảng ghi trung vị.

| Thread | Cũ (commit/s) | Mới (commit/s) | p99 cũ | p99 mới |
|---|---|---|---|---|
| 1 | 1.446 | 1.427 | 1,3 ms | 1,3 ms |
| 4 | 402 | 874 | 6,5 ms | 7,6 ms |
| 16 | 1.226 | 4.648 | 350 ms | 10,8 ms |

**Cách đọc bảng:**

- **Chỉ so theo hàng.** Ổ này có hai chế độ fsync, ~0,6 ms và ~2,5 ms, và tự nhảy giữa hai chế độ. Hàng 4 thread rơi phần lớn vào chế độ chậm, nên số tuyệt đối thấp hơn hàng 1 thread. Khoảng dao động rộng: ở 16 thread là 370–1.357 (cũ) và 2.777–6.057 (mới).
- **1 thread không nhanh hơn**: không có ai để gom chung.
- **p99 ở 16 thread giảm mạnh** vì trước đây thread vừa commit xong thường giành lại slot ngay, để thread khác chờ rất lâu.
- **p50 ở 16 thread tăng** (0,74 → 2,85 ms) cũng vì lý do đó: bản cũ phục vụ nhanh một số ít thread và bỏ đói phần còn lại.
- Đây là số của storage engine, không qua SQL và TCP. Một worker settlement dùng một kết nối **không** nhanh hơn; muốn hưởng lợi phải có nhiều kết nối ghi song song.

```bash
cd loopdb
cargo run --release --bin loopdb-bench -- ./bench-data 5 1 4 16
cargo test --release --test group_commit
```

Đo lại bên trong kernel bằng eBPF ([kernel 03 §10](../kernel/03-ebpf-fsync-latency.md)): trên một đĩa thật có fsync ~12 ms, 8 thread cho 4 commit mỗi fsync (hai nhóm thay phiên, mỗi commit chờ 2 fsync), 64 thread cho 25,6. Số fsync loopdb tự đếm khớp đúng với số `fdatasync` kernel thấy. `commit_delay`/`commit_siblings` như PostgreSQL (mặc định tắt) được thử ở [kernel 03 §11](../kernel/03-ebpf-fsync-latency.md): chờ 1 ms cho 8 thread nhanh hơn 16% và p50 thấp hơn 26%, chờ 4 ms thì mất hết lợi ích, và trên RAM disk thì chậm đi 30%. Qua `loopdb-server` với 1/8/64 kết nối PostgreSQL ([kernel 03 §12](../kernel/03-ebpf-fsync-latency.md)): trên đĩa thật thì SQL và TCP không làm đổi gì, cả throughput lẫn kích thước nhóm. Chi phí thật của chúng là ~0,4 ms mỗi commit (thấy trên RAM disk). Giao dịch gửi `BEGIN`/`INSERT`/`COMMIT` thành ba message thì giữ slot ghi qua một round trip: ở 64 kết nối nó chỉ đạt một nửa throughput và 12,8 commit mỗi fsync (so với 29,9), trên cả đĩa thật lẫn RAM disk. Gửi ba message đó trong một lần `write` (pipeline, [kernel 03 §13](../kernel/03-ebpf-fsync-latency.md)) thì slot không còn chờ mạng: 64 kết nối lại gấp đôi throughput và 25 commit mỗi fsync. Server giờ gom câu trả lời của cả pipeline vào một `send()`. Không đổi client: với `--optimistic-txn` ([loopdb 26](26-optimistic-transactions.md)), giao dịch chỉ giữ slot lúc COMMIT chạy lại nó, nên cũng gần gấp đôi throughput (1.358 → 2.558 commit/s) và 24,8 commit mỗi fsync.

## 8. Giới hạn

- Vẫn một writer. Giao dịch nhiều câu lệnh giữ slot qua các vòng mạng, và khi đó mạng là nút cổ chai chứ không phải fsync.
- Commit kích hoạt checkpoint giữ slot qua vài lần fsync. Nếu một reader cũ chặn việc reset WAL, **mọi** commit sau ngưỡng đều thử checkpoint, và lợi ích gom nhóm mất đi cho tới khi reader đó đóng.
- Mở lại database sau một lần fsync lỗi vẫn tin nội dung đọc từ page cache. Nếu đĩa từng báo lỗi, nên khởi động lại máy hoặc khôi phục từ bản sao.

## Câu hỏi tự kiểm tra

1. Vì sao writer được đọc dữ liệu chưa bền còn reader thì không?
2. Nếu chốt `goal` sau khi fsync xong, hãy kể một kịch bản cụ thể làm mất giao dịch đã ACK.
3. Vì sao trả lỗi `duplicate key` quá sớm nguy hiểm với consumer idempotent?
4. Vì sao không thử lại fsync sau khi nó báo lỗi?
5. Thêm "linger" 1 ms sẽ giúp tải nào và hại tải nào?
