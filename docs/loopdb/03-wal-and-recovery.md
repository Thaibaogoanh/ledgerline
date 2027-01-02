# 03 — WAL và khôi phục sau sự cố

[← 02 Storage và OS](02-storage-and-os.md) · [Mục lục](../README.md) · Tiếp: [04 — Giao dịch và snapshot](04-transactions-and-snapshots.md)

## 1. Bài toán

Một giao dịch sửa nhiều trang (một lá B+tree, có khi thêm node cha và một lá mới do split). Ta cần hai lời hứa:

- **Atomicity:** sau sự cố, hoặc **mọi** trang của giao dịch được áp dụng, hoặc **không trang nào**;
- **Durability:** `commit()` đã trả `Ok` thì không bao giờ mất.

Ghi thẳng từng trang vào `ledger.db` thì không giữ được lời hứa nào: chết giữa chừng sẽ để lại cây nửa cũ nửa mới, con trỏ trỏ vào trang chưa kịp ghi.

## 2. Định dạng WAL

```
ledger.db-wal
┌──────────────── header 32 byte ────────────────┐
│ "LOOPWAL1" │ version │ page size │ salt1 │ salt2 │ - │ CRC(0..28) │
└────────────────────────────────────────────────┘
┌── frame 0 ─────────────────────────────────────┐
│ page id │ commit │ salt1 │ salt2 │ CRC │ - │  ảnh trang 8192 byte  │
└────────────────────────────────────────────────┘
┌── frame 1 ... frame cuối của giao dịch: commit = số trang của DB ──┐
```

- **commit = 0** ở frame thường; frame cuối của giao dịch ghi **kích thước DB (số trang)**. Frame này chính là "dấu commit".
- **CRC của frame** tính trên 16 byte đầu của header cộng toàn bộ ảnh trang. Frame rách (ghi dở) gần như chắc chắn sai CRC.
- **Salt** là giá trị ngẫu nhiên mới cho mỗi *thế hệ* WAL (mỗi lần reset). Sau khi reset, thế hệ mới ghi đè lên file từ đầu, và frame của thế hệ cũ vẫn nằm phía sau (§5.1). Các frame đó mang salt cũ nên không bao giờ bị nhầm là hợp lệ.

## 3. Giao thức commit (`wal.rs::append_txn`, `db.rs::commit`)

```
1. seal mọi trang bẩn (CRC trong trang)
2. dựng buffer: frame_1 … frame_n (frame_n mang dấu commit)
3. pwrite(buffer, offset = header + số_frame × FRAME_SIZE)   ← 1 syscall
4. WAL index += các frame mới, mx = frame cuối; nhả writer slot (chỉ writer kế tiếp thấy)
5. fdatasync(wal), dùng chung với các giao dịch khác          ← điểm bền
6. durable = frame cuối đã fsync (từ đây reader mới thấy)
7. trả Ok cho người gọi
```

**Vì sao đúng:**

- Trước bước 5, chết ở đâu cũng không sao: frame commit chưa chắc nằm bền trên đĩa, nên khôi phục sẽ bỏ cả giao dịch → atomicity.
- Sau bước 5, mọi frame của giao dịch đã bền → khôi phục sẽ nhận → durability.
- Bước 6 sau bước 5, nên **không reader nào thấy dữ liệu chưa bền**. Writer kế tiếp thì được xây trên dữ liệu đó, vì nó cũng chỉ ACK sau một fsync phủ cả hai ([loopdb 11](11-group-commit.md)). Nếu đảo thứ tự, một reader có thể thấy giao dịch rồi giao dịch đó lại mất sau sự cố (lỗi kiểu "dirty read qua crash").

**Vì sao không cần UNDO.** Trang chưa commit chỉ sống trong `WriteTxn.dirty` (RAM) và không bao giờ được ghi vào WAL trước bước commit, cũng không vào file chính. Đây là chính sách **no-steal**: buffer pool không được "đánh cắp" trang của giao dịch chưa commit để ghi xuống đĩa. Không có gì chưa commit trên đĩa thì không có gì phải hoàn tác. Cái giá là giao dịch ghi phải vừa RAM.

## 4. Thuật toán khôi phục (`Wal::open`)

```
đọc header → sai magic/CRC/version? → WAL rỗng mới (không có gì đã commit)
pending = [], committed = []
for i = 0, 1, 2, ...:
    frame i đọc đủ 8216 byte?             không → dừng (đuôi bị cắt)
    salt khớp và CRC đúng?                 không → dừng (đuôi rách/rác)
    pending += frame i
    frame i là frame commit?               có → committed += pending; pending = []
cắt file về: header + |committed| × FRAME_SIZE   (bỏ pending và phần rác)
fsync   ← kể cả khi không cắt gì: frame vừa nhận có thể chỉ nằm trong page cache (loopdb 11 §5)
```

Sau đó `Database::open` dựng WAL index (trang → các số frame), đặt `mx` = frame cuối, `db_size` = giá trị trong frame commit cuối, rồi **checkpoint ngay** để file chính bắt kịp và WAL trở lại rỗng.

**Vì sao "dừng ở frame hỏng đầu tiên" là đúng.** Frame được append tuần tự. Một frame hỏng nghĩa là lần ghi cuối chưa hoàn tất; mọi thứ phía sau nó thuộc cùng lần ghi dở, hoặc là rác của thế hệ cũ. Commit nào đã fsync xong thì nằm trọn phía trước.

**Vì sao cắt đuôi.** Nếu để nguyên, lần commit sau sẽ ghi frame mới chồng lên phần rác; phần rác *nằm sau* frame mới có thể vô tình hợp lệ (cùng salt) và bị đọc nhầm ở lần khôi phục sau. MessageQueueCplusplus đã có đúng lỗi này (record mới ghi nối sau phần rác) và đã được sửa ở commit `fix(storage)`.

## 5. Checkpoint và reset WAL

WAL không thể dài mãi: khôi phục chậm dần, và đọc một trang phải tra WAL index. Checkpoint (`db.rs::checkpoint_locked`):

1. `limit = min(snapshot của reader cũ nhất, durable.mx)`: không chép frame chưa fsync. Không chép phiên bản mà một reader cũ hơn không được thấy;
2. với mỗi trang, lấy phiên bản mới nhất có frame ≤ `limit` mà chưa chép, đọc từ WAL rồi `pwrite` vào `ledger.db` tại `id × 8192`;
3. **fsync `ledger.db`**;
4. xóa bản cũ `(id, 0)` của các trang đó khỏi cache;
5. nếu mọi frame đã chép **và** không reader nào giữ snapshot cũ hơn `mx` → reset WAL (salt mới, fsync header), xóa WAL index. File **không** bị cắt, xem §5.1.

**Thứ tự 3 trước 5 là bắt buộc.** Reset WAL trước khi file chính bền thì mất điện sẽ làm mất dữ liệu: WAL đã xóa mà trang trong file chính chưa nằm trên đĩa.

**Chết giữa checkpoint thì sao.** File chính có thể chứa vài trang mới, có thể có trang rách. WAL vẫn còn nguyên, vì reset chỉ chạy sau fsync. Lần mở sau khôi phục từ WAL và checkpoint lại, ghi đè mọi trang liên quan bằng ảnh đầy đủ. Việc này idempotent: chép cùng một ảnh trang hai lần cho cùng kết quả.

### 5.1. Reset giữ nguyên file

Đến `5230aeb`, reset cắt WAL về 0 byte rồi ghi header. Nhưng [kernel 03 §15](../kernel/03-ebpf-fsync-latency.md) đo được rằng `pwrite` nối vào cuối file tốn 30–90 µs, còn ghi đè lên block đã có chỉ 7–9 µs. Vì vậy mỗi lần cắt bắt thế hệ WAL sau phải cấp phát lại mọi block. Giờ reset làm như SQLite: giữ file, ghi header với salt mới, **fsync header**, rồi thế hệ sau ghi đè frame cũ từ đầu.

**Vì sao an toàn.** Nhờ thứ tự: header mới bền trên đĩa trước khi frame mới nào được ghi. Sau một lần mất điện chỉ có hai trường hợp:

- header trên đĩa là header mới: mọi frame cũ mang salt cũ, và khôi phục dừng ở frame cũ đầu tiên;
- header vẫn là header cũ: chưa có frame mới nào được ghi, nên khôi phục chạy lại **toàn bộ** thế hệ cũ. File chính đã chứa đúng trạng thái đó (reset chỉ chạy sau bước 3), nên chạy lại không đổi gì.

Bỏ fsync đó thì có trường hợp thứ ba. Page cache có thể đưa vài frame mới xuống đĩa trước header. Khôi phục đọc header cũ, nhận một **đoạn đầu** của thế hệ cũ, tức phiên bản cũ hơn của các trang mà file chính đã có bản mới hơn. Mô phỏng mất điện ([loopdb 09](09-power-loss.md)) bắt được đúng điều này. Khi bỏ fsync, `group_commit_survives_every_simulated_power_cut` đỏ: B+tree đọc phải một trang hỏng.

**Frame cũ của chính thế hệ hiện tại thì khác.** Checksum frame không nối chuỗi ([loopdb 26 §5.2](26-optimistic-transactions.md)). Giả sử một frame chưa commit của thế hệ hiện tại còn nằm sau đoạn hợp lệ, rồi một commit mới ghi frame nối sau nó. Khôi phục sẽ ghép hai thứ đó lại. Vì vậy `Wal::open` vẫn cắt mọi thứ sau đoạn hợp lệ và fsync trước khi ghi gì thêm, như trước. Frame của thế hệ cũ nằm sau đó thì vô hại (khác salt). Chúng bị cắt ở lần mở sau nhưng không bị tính vào `wal_bytes_discarded_at_open`.

**Salt.** Giờ frame cũ thật sự nằm lại trong file, nên salt mới không được trùng salt cũ. salt-1 là bộ đếm thế hệ (cộng 1 mỗi lần reset), nên không lặp lại trong một file. salt-2 là số ngẫu nhiên. SQLite làm đúng như vậy. Khi header hỏng thì salt cũ không còn biết được, nên file bị cắt về 0.

**`Options::wal_size_limit`** (mặc định 64 MiB, như `journal_size_limit` của SQLite). Một WAL dài ra lúc reader chặn checkpoint sẽ bị cắt về kích thước này khi reset. Đặt 0 thì luôn cắt, như trước.

**Đo.** QEMU, kernel debug 6.12 (KASAN, lockdep), nên chỉ tỉ lệ là đáng tin. So với `5230aeb`. Mỗi bản build trong thư mục riêng, có in sha256 của binary (xem phần "bài học" bên dưới). `loopdb-bench`, engine trực tiếp, `fsynclat -w` đo `pwrite` và `fdatasync`:

| FS | thread | | trước (cắt WAL) | **sau (giữ file)** |
|---|---|---|---|---|
| RAM disk (ext2) | 1 | commit/s | 3.133–3.801 | **9.755–9.956** |
| | | `pwrite` trung bình | 101–121 µs | **14,5–15,6 µs** |
| | | `fdatasync` trung bình | 125–154 µs | 72–74 µs |
| virtio (ext4) | 64 | commit/s | 1.490–1.535 | **4.279–4.463** |
| | | `fdatasync` trung bình | ~17–18 ms | **4,5–4,6 ms** |

Qua `loopdb-server`, 64 kết nối, 2 lượt × 5 giây, commit/s (min–max):

| FS | kiểu | trước | **sau** | `fdatasync` trước → sau |
|---|---|---|---|---|
| RAM disk | `update-opt` | 2.892 (2.705–3.079) | **5.036** (4.367–5.704) | 0,21 → 0,13 ms |
| RAM disk | `txn-opt` | 2.602 (2.326–2.878) | **5.031** (4.021–6.041) | 0,24 → 0,15 ms |
| RAM disk | `txn` (một writer) | 1.672 | 2.164 | |
| virtio | `update-opt` | 1.201 (1.142–1.260) | **3.126** (3.087–3.164) | 21 → 5,1 ms |
| virtio | `txn-opt` | 1.412 | **2.555** | 18,7 → 7,1 ms |
| virtio | `txn` | 1.273 | 1.582 | 17,4 → 4,7 ms |

Hai điều khác nhau đang xảy ra:

- **RAM disk:** đúng như kernel 03 §15 dự đoán. `pwrite` từ ~110 µs xuống ~15 µs vì không còn cấp phát block. Slot được giải phóng sớm hơn, nên commit/s tăng.
- **virtio (ext4):** phần thắng lớn không nằm ở `pwrite` mà ở **`fdatasync`**, từ ~18 ms xuống ~5 ms. Khi file lớn ra, `fdatasync` phải commit journal của ext4 (kích thước file và bản đồ block là metadata cần cho việc đọc lại dữ liệu). Khi chỉ ghi đè block đã có, không có metadata nào như vậy thay đổi, và `fdatasync` chỉ cần đẩy dữ liệu xuống rồi flush. Đây chính là khác biệt giữa `fdatasync` và `fsync`.

Số lượt chạy ít, và nhiễu giữa các lần chạy nối tiếp nhau khoảng ±30%: `78b6624` và `5230aeb` có code loopdb y hệt nhau, nhưng `txn-opt` trên RAM disk cho 3.734 và 2.602. Các bước tăng ở trên (×1,7 đến ×3) lớn hơn mức nhiễu đó nhiều, và khớp với thay đổi của `fdatasync`/`pwrite` mà eBPF đo được. Không nên tin chính xác từng con số.

**Bài học về đo A/B.** Lần đo đầu của thay đổi này đã chạy nhầm binary cũ. Nguyên nhân: script giải nén cây nguồn của hai bản vào **cùng một** thư mục build và giữ nguyên mtime của file. Cargo quyết định build lại hay không chỉ theo mtime, nên bản "mới" chạy lại binary cũ. Dấu vết: log của bản mới vẫn in `resets 20` với WAL 2 MiB, tức hành vi cắt file. Giờ mỗi bản có thư mục riêng, giải nén với mtime mới (`tar -m`), và in sha256 của binary trước khi đo. Lỗi này cũng làm sai các số A/B đã công bố cho [loopdb 26 §5.2 và §5.3](26-optimistic-transactions.md). Các số ở đó đã được đo lại.

## 6. Kiểm chứng

| Test | Kiểm tra gì | Kết quả |
|---|---|---|
| `torn_wal_recovers_last_full_commit` | Xây 40 commit chỉ nằm trong WAL, ghi lại độ dài WAL và nội dung mong đợi sau mỗi commit. Cắt WAL ở 60 vị trí ngẫu nhiên → mở → nội dung phải bằng commit cuối cùng có `độ dài ≤ vị trí cắt` | Xanh |
| `corrupted_frame_drops_that_commit_and_everything_after` | Lật 1 byte giữa commit thứ 20 → còn đúng 19 commit, và `wal_bytes_discarded_at_open > 0` | Xanh |
| Mutation | Sửa recovery để nhận cả frame chưa commit → test cắt WAL chuyển đỏ | Đỏ đúng như mong đợi, rồi hoàn lại |
| 5 test trong `wal.rs` (§5.1) | Reset giữ file và thế hệ sau ghi đè lên nó; reset hai lần liền không khôi phục gì; WAL dài hơn `wal_size_limit` bị cắt; frame rách của thế hệ hiện tại được tính vào `discarded`, frame thế hệ cũ thì không; header hỏng thì file bị cắt về 0 | Xanh |
| `wal_resets_overwrite_the_file_instead_of_growing_it` | 200 commit, reset mỗi 8 frame: sau lần reset đầu không còn lệnh cắt WAL, và không lần ghi nào vượt qua điểm cao nhất của thế hệ đầu | Xanh |
| Mutation §5.1 | 9/9 bị giết: bỏ fsync header (power-loss test đỏ), dùng lại salt cũ (hai power-loss test đỏ, [loopdb 09](09-power-loss.md)), salt-1 ngẫu nhiên, luôn cắt, không bao giờ cắt, header hỏng mà giữ frame cũ, tính cả frame cũ, không tính phần sau đoạn quét, khi mở không cắt đuôi | Đỏ đúng như mong đợi, rồi hoàn lại |
| `loopdb-crashtest` | 200 lần kill cứng tiến trình đang commit liên tục: mọi giao dịch đã ACK đều còn, không giao dịch nào dở dang | 35.334 giao dịch, 0 vi phạm |

### Kiểm chứng mất điện thật

Kill tiến trình không làm mất page cache của OS. Muốn kiểm tra đúng đường fsync:

- chạy loopdb trong một VM, cho nó commit liên tục và ghi ACK ra ngoài VM (qua mạng); tắt nguồn VM đột ngột (Hyper-V "Turn Off", `virsh destroy`); khởi động lại và đối chiếu ACK;
- trên Linux, dùng `dm-flakey` hoặc `dm-log-writes` để mô phỏng thiết bị đánh rơi các lần ghi chưa flush.

Giai đoạn 5 đã thêm cách thứ ba, chạy được trên CI: ghi lại mọi write/truncate/fsync rồi dựng lại 1.115 trạng thái đĩa sau khi cắt điện, ở mọi điểm của workload. Xem [loopdb 09](09-power-loss.md). Reset cứng VM vẫn là bước tiếp theo nếu cần bằng chứng vật lý.

## 7. So sánh với các database thật

| | loopdb | SQLite (WAL mode) | PostgreSQL | InnoDB (MySQL) |
|---|---|---|---|---|
| Nội dung WAL | Ảnh trang đầy đủ | Ảnh trang đầy đủ | Bản ghi thay đổi (+ ảnh trang đầy đủ lần đầu sau checkpoint) | Redo log vật lý–logic; undo riêng |
| UNDO | Không cần (no-steal) | Không cần | Không cần cho heap (MVCC giữ phiên bản cũ) | Có (undo log) |
| Ai ghi file chính | Checkpoint | Checkpoint | Background writer + checkpointer | Page cleaner |
| Chống torn page | WAL có ảnh đầy đủ | Như loopdb | `full_page_writes` | Doublewrite buffer |
| Nhiều writer | Không | Không | Có | Có |

ARIES (Mohan et al., 1992) là thuật toán tổng quát mà PostgreSQL và InnoDB dựa vào: cho phép "steal" (trang chưa commit xuống đĩa) và "no-force" (commit không ép ghi trang), nên cần cả REDO lẫn UNDO, có Compensation Log Record. loopdb chọn mô hình hẹp hơn nhưng chứng minh được đầy đủ. ARIES là hướng nâng cấp khi cần giao dịch lớn hơn RAM.

## 8. Câu hỏi tự kiểm tra

1. Vì sao chỉ cho reader thấy frame mới **sau** fsync? Đảo lại thì lỗi gì xuất hiện?
2. Salt bảo vệ khỏi kịch bản nào cụ thể?
3. Vì sao reset WAL phải chờ tới khi không reader nào giữ snapshot cũ?
4. Group commit (một fsync cho nhiều giao dịch) thay đổi bước nào trong giao thức commit, và ảnh hưởng tới latency của từng giao dịch thế nào?
5. Reset giữ file: vì sao header mới phải được fsync **trước** frame đầu tiên của thế hệ mới? Vẽ trạng thái đĩa sau mất điện nếu không fsync.
6. Vì sao salt-1 phải là bộ đếm chứ không được là số ngẫu nhiên, khi file không còn bị cắt?
7. Trên ext4, vì sao `fdatasync` sau một lần ghi đè rẻ hơn nhiều so với sau một lần ghi nối vào cuối file?
