# loopdb 26: giao dịch lạc quan, kiểm bằng cách chạy lại

[Mục lục tài liệu](../README.md) · [loopdb 07 §7: máy trạng thái giao dịch](07-sql-layer.md) · [loopdb 11: group commit](11-group-commit.md) · [kernel 03 §12–§14: đo qua server](../kernel/03-ebpf-fsync-latency.md)

Code:
- [db.rs](../../loopdb/src/db.rs): `Database::begin_speculative`, `WriteTxn::commit_optimistic`, `Stats.optimistic_*`;
- [session.rs](../../loopdb/src/sql/session.rs): trạng thái `InSpec`, `Logged`, `Digest`, `replay`, `Session::set_optimistic`;
- [pgwire.rs](../../loopdb/src/pgwire.rs): `Server::optimistic_transactions`; `loopdb-server --optimistic-txn`;
- test [optimistic.rs](../../loopdb/tests/optimistic.rs), [pgwire.rs](../../loopdb/tests/pgwire.rs) (`optimistic_server_lets_open_transactions_write_side_by_side`).

Bài tập 6 của kernel 03. loopdb chỉ có **một** writer. Một giao dịch tường minh lấy slot ghi ở câu ghi đầu tiên, và giữ nó đến COMMIT. Client gửi `BEGIN`, `INSERT`, `COMMIT` rồi chờ từng câu trả lời, nên slot bị giữ qua một round trip mạng. Ở 64 kết nối, mọi writer khác xếp hàng sau round trip đó: throughput còn một nửa, và mỗi fsync chỉ gom được 8,8 commit thay vì 25 ([kernel 03 §12.4](../kernel/03-ebpf-fsync-latency.md)).

Pipeline sửa được, nhưng phải sửa ở client (§13 của kernel 03). Bài này sửa ở server: giao dịch ghi **không giữ slot** cho tới COMMIT.

## 0. Ý tưởng

Trong loopdb, một `WriteTxn` vốn đã hoàn toàn riêng tư cho tới lúc commit:
- trang bị sửa là bản sao trong `dirty`;
- trang mới lấy số từ `db_size` của snapshot;
- không có gì chung bị đụng tới trước khi `commit` append vào WAL.

Slot ghi chỉ bảo đảm một điều: snapshot của writer là trạng thái mới nhất. Nên có thể cho nhiều giao dịch cùng ghi trên snapshot riêng (`begin_speculative`, không lấy slot), miễn là lúc COMMIT kiểm được rằng kết quả vẫn đúng.

```text
BEGIN            INSERT ...                   COMMIT
  │  (snapshot S)  │ ghi trang riêng, không slot  │ lấy slot
  │                │ ghi lại câu lệnh + digest    │  ├─ mx vẫn = S: commit trang riêng
  │                │ của cái client thấy          │  └─ mx > S: chạy lại các câu lệnh trên
  │                │                              │     trạng thái mới nhất, so digest
  │                │                              │       ├─ giống hết: commit bản chạy lại
  │                │                              │       └─ khác: 40001, không ghi gì
```

Slot giờ chỉ bị giữ trong lúc COMMIT kiểm tra (vài chục µs), không bao giờ qua mạng.

## 1. Kiểm cái gì: trang hay kết quả

Cách thường gặp (Hekaton, FoundationDB, `BEGIN CONCURRENT` của SQLite) kiểm **tập đã đọc**: nếu trang hay khóa mà giao dịch đã đọc bị một commit khác đổi, thì hủy. Với loopdb cách đó vô dụng cho đúng tải cần sửa. Mọi `INSERT` với id tăng dần đều rơi vào **cùng một lá cuối** của B+tree, và cùng đọc gốc của cây. Nên hai giao dịch chồng nhau luôn "xung đột" ở mức trang, dù chúng chèn những dòng khác nhau.

loopdb kiểm **kết quả**. Session ghi lại mỗi câu lệnh (kèm tham số và cài đặt planner lúc chạy), cùng một digest của những gì client đã thấy: cột, từng dòng theo thứ tự, và tag (`INSERT 0 1`). Lúc COMMIT, nếu đã có ai commit kể từ snapshot, thì các câu lệnh được chạy lại trên một `WriteTxn` thật, có slot, trên trạng thái mới nhất. Nếu câu nào cho digest khác (hay lỗi, ví dụ giờ trùng khóa), thì không ghi gì và trả `40001`. Nếu giống hết, thì commit **bản chạy lại**, không phải trang riêng cũ.

### Vì sao vẫn serializable

Bản được commit là kết quả chạy toàn bộ giao dịch **một mạch, dưới slot**, tại thời điểm COMMIT. Đó đúng là một lịch tuần tự. Client thì đã thấy kết quả của lần chạy đầu. Nhưng chúng giống hệt kết quả của lần chạy lại, câu nào cũng vậy. Client chỉ biết về giao dịch qua những kết quả đó, nên nó không phân biệt được hai lần chạy. Mọi câu lệnh nó gửi sau đó là hàm của những gì nó đã thấy, nên cũng y như nhau. Kết luận: lịch sử này tương đương với việc giao dịch chạy trọn vẹn tại điểm COMMIT.

Ví dụ trong [optimistic.rs](../../loopdb/tests/optimistic.rs):

| tình huống | kiểm theo trang | kiểm theo kết quả (loopdb) |
|---|---|---|
| hai `INSERT` khác khóa vào cùng lá | hủy một bên | cả hai commit (`writers_no_longer_wait_for_each_other`) |
| hai `UPDATE bal = bal + x` cùng dòng | hủy một bên | cả hai commit, không mất lần cộng nào: 100 + 10 + 20 = 130 (`a_blind_increment_is_replayed_not_lost`) |
| `SELECT bal` (100), rồi `UPDATE bal = 110` do client tính, song song với một giao dịch y vậy | hủy một bên | hủy: chạy lại `SELECT` giờ ra 110 (`a_changed_read_is_a_conflict`) |
| hai `INSERT` cùng khóa | hủy một bên | `40001` cho bên commit sau (`a_duplicate_key_found_at_replay_is_a_conflict`) |
| đọc dòng 2, ai đó ghi vào bảng khác, rồi ghi dòng 2 | hủy (một writer cũ cũng hủy: `40001` khi nâng cấp) | commit (`a_read_of_untouched_data_survives_a_concurrent_commit`) |

Dòng thứ hai là điểm hay: `bal = bal + 20` cho client thấy `UPDATE 1` dù chạy trên 100 hay trên 110. Nên chạy lại trên 110 là hợp lệ, và không có cập nhật nào bị mất. Trang riêng cũ (120) thì sai, nên không bao giờ được dùng khi đã có người commit trước.

### Digest

`Digest` là hai SipHash (`DefaultHasher`) được mồi khác nhau, tổng cộng 128 bit. Đầu vào là số cột, tên và kiểu từng cột, từng dòng theo thứ tự, rồi `Outcome`. Hai lần chạy cho client kết quả khác nhau mà trùng digest có xác suất cỡ 2⁻¹²⁸. Giữ digest thay vì giữ nguyên các dòng vì một `SELECT` lớn trong giao dịch không nên phải nằm lại trong bộ nhớ đến COMMIT. Nếu một client cố tình tạo va chạm, thì chỉ chính giao dịch của nó thấy dữ liệu cũ. Cái được ghi luôn là bản chạy lại trên trạng thái thật.

## 2. Các chi tiết dễ sai

- **Ghi tiếp trên snapshot của lần đọc.** Giao dịch bắt đầu bằng `SELECT` có snapshot đọc S. Đến câu ghi đầu tiên, `begin_speculative(Some(S))` tiếp tục trên **chính** S, không lấy snapshot mới nhất. Nếu lấy snapshot mới nhất thì một commit chen giữa `SELECT` và `UPDATE` sẽ "biến mất": lúc COMMIT không ai commit sau snapshot mới, nên trang riêng được nhận mà `SELECT` cũ (100) không bị chạy lại. Test `a_commit_between_the_read_and_the_write_is_caught`, và mutant "upgrade on latest snapshot" bị nó giết.
- **Chế độ chốt ở BEGIN.** `set_optimistic(true)` giữa chừng không đổi giao dịch đang mở (`txn_optimistic`). Các lần đọc trước đó chưa được ghi lại, nên chạy lại sẽ thiếu chúng. Test `the_mode_is_fixed_when_the_transaction_begins`.
- **Lỗi khi chạy lại.** Lỗi phụ thuộc dữ liệu (`Error::Sql`, `TooLarge`: trùng khóa, thiếu quyền vì vừa bị `REVOKE`, ...) là "kết quả khác", nên trả `40001`. Lỗi I/O hay `Broken` thì được trả nguyên.
- **Lỗi trong lần chạy đầu.** Như trước: giao dịch thành `Failed`, COMMIT trả `ROLLBACK`. Nó không commit gì, nên không cần kiểm.
- **Giao dịch không ghi gì** (`UPDATE` không khớp dòng nào) thì không cần slot: nó là một lần đọc tại snapshot.
- **Chờ fsync.** Bản chạy lại bị từ chối vẫn `rollback()`, tức chờ cho những gì nó đã đọc được fsync xong. Client thử lại sẽ không hành động dựa trên một commit có thể mất.
- **Đếm writer.** Giao dịch lạc quan được tính trong `writers_active` như mọi giao dịch ghi (`commit_siblings`, kernel 03 §11). Trang riêng của nó bị bỏ **trước** khi chờ fsync, nên một giao dịch không bị đếm hai lần.
- **Không giữ slot thì không có timeout.** `holds_writer()` trả false, nên `idle_in_transaction_timeout` không cắt một giao dịch lạc quan đang ngồi chờ. Nó chỉ giữ một snapshot, như giao dịch đọc, nên không chặn writer nào.

## 2.1. Checkpoint: hai lỗi lần đo đầu tìm ra

Lần đo đầu trong QEMU (64 kết nối, đĩa virtio) cho `txn-opt` **237** commit/s, trong khi `txn` được 798. p99 lên 3,4 giây, và 25 lần `55P03` (chờ slot ghi quá 5 giây). Trên RAM disk thì ngược lại, `txn-opt` nhanh hơn 30%. Một thứ tệ hẳn đi khi fsync đắt thường là một fsync đang nằm dưới slot.

**Lỗi 1 (có từ trước, giờ mới lộ): checkpoint ở mọi commit.** Khi WAL vượt `checkpoint_after_frames` (1.000 frame), commit làm thêm ba việc, đều trong lúc giữ slot: chờ fsync của chính nó, chép frame vào file chính, rồi fsync file chính. Nếu còn một giao dịch giữ snapshot cũ thì WAL không reset được, nên commit **kế tiếp** lại thấy WAL quá ngưỡng, và lại checkpoint. Kết quả là hai fsync dưới slot cho mỗi commit. Test `a_checkpoint_blocked_by_a_reader_is_not_retried_at_every_commit`: với một reader giữ snapshot cũ, code cũ làm **94 checkpoint cho 100 commit**. Sửa: checkpoint không reset được thì lần sau chờ thêm `checkpoint_after_frames` frame nữa (`checkpoint_at`). Giờ là tối đa 11 checkpoint. Ở chế độ một writer, lỗi này cần một luồng đọc liên tục mới lộ ra. Ở chế độ lạc quan, lúc nào cũng có vài chục giao dịch mở, nên nó xảy ra ngay.

**Lỗi 2: WAL không bao giờ reset.** Sửa xong lỗi 1, `txn-opt` lên 2.184 commit/s, nhưng WAL dài **74–100 MiB sau 5 giây**, so với 2–7 MiB ở các kiểu khác. WAL chỉ reset được khi không còn snapshot nào cũ hơn trạng thái mới nhất. Với 64 giao dịch lạc quan chồng nhau, lúc nào cũng có vài cái cũ. SQLite cũng có đúng hiện tượng này ("checkpoint starvation": reader liên tục làm WAL lớn mãi).

Sửa: giao dịch lạc quan giữ snapshot trong một bảng riêng (`spec_readers`), và checkpoint **không chờ** chúng. Nếu có cái nào cũ hơn trạng thái mới nhất, checkpoint tăng `spec_epoch` **trước** khi ghi trang nào vào file chính. Điều này an toàn vì giao dịch lạc quan không cần snapshot để commit: COMMIT chạy lại trên trạng thái mới nhất. Nó chỉ cần snapshot để **đọc tiếp**. Mỗi lần đọc trang trên snapshot lạc quan kiểm epoch **sau** khi đọc: nếu epoch đã đổi, trang có thể là bản mới hơn từ file chính, nên câu lệnh nhận `40001`. Kiểm sau khi đọc là đủ: epoch đổi trước khi checkpoint ghi, nên một lần đọc có thể đã thấy trang mới cũng sẽ thấy epoch mới.

Trong bài đo, giao dịch bị hết hạn gần như luôn đang đứng giữa `INSERT` và `COMMIT`, tức không đọc gì thêm, nên không có lỗi nào. Giao dịch đọc thường (`ReadTxn`) vẫn giữ WAL như trước (`an_ordinary_reader_still_holds_the_wal_back`).

## 2.2. Kiểm theo trang trước, chạy lại sau

Chạy lại tốn thêm một lần chạy giao dịch dưới slot. Nhiều khi việc đó là thừa: nếu mọi commit từ lúc có snapshot chỉ đụng tới những trang giao dịch **không** đọc và **không** ghi, thì chạy lại sẽ đọc đúng những trang cũ và sinh đúng những trang riêng nó đang giữ. Nên lúc COMMIT, giữa đường nhanh (chưa ai commit) và chạy lại, có thêm một bước (`unchanged_since_snapshot`):

```text
COMMIT, dưới slot:
  mx không đổi                                        → nhận trang riêng      (unchanged)
  không trang nào đã đọc hay đã ghi có frame mới hơn  → nhận trang riêng      (validated)
  còn lại                                             → chạy lại, so digest   (replayed / 40001)
```

**Tập đã đọc.** `WriteTxn::page` và `page_mut` ghi lại id mọi trang đọc từ snapshot. `State.index` giữ mọi phiên bản của mỗi trang theo số frame, nên "có ai đổi trang P kể từ snapshot không" chỉ là: frame cuối của P có lớn hơn `snap.mx` không.

**Ba trường hợp "không biết", đều đi chạy lại:**
- **WAL đã reset kể từ snapshot** (`frame_base > snap.mx`). Phiên bản cũ hơn lần reset không còn trong `index`, nên một trang bị đổi **trước** lần reset trông như chưa hề đổi. Test `a_wal_reset_since_the_snapshot_sends_the_transaction_to_the_replay`: `a` ghi một trang, `w` ghi cùng trang đó, rồi commit ở bảng khác cho tới khi WAL reset. Nếu bỏ điều kiện này, trang riêng của `a` được nhận và dòng của `w` mất.
- **Cả hai đều cấp phát trang.** `allocate` lấy số từ `db_size` của snapshot, nên hai giao dịch cùng phát số 4, 5, 6, ... Phép kiểm trang đã ghi cũng bắt được trường hợp này (số trang trùng đã có frame mới), nên hai điều kiện che cho nhau. Mutant bỏ từng cái riêng lẻ sống sót, còn bỏ cả hai thì bị giết.
- **Một trang đã đọc hay đã ghi có frame mới hơn.**

**Kích thước database.** Khi nhận trang riêng, `db_size` là `max(mới nhất, của giao dịch)`. Nếu giao dịch không cấp phát gì mà lấy lại kích thước của snapshot, thì các trang người khác vừa cấp phát sẽ bị phát lại cho người sau (`a_validated_commit_keeps_the_latest_database_size`).

**Lỗi test tìm ra: các lần đọc trước câu ghi đầu tiên.** Giao dịch bắt đầu bằng `SELECT` chạy ở `InRead`, trên một `ReadTxn` thường. Lúc đó chưa có `WriteTxn` nào để ghi lại tập đã đọc. Bản đầu tiên vì vậy bỏ sót đúng những lần đọc quan trọng nhất: đọc rồi mới ghi. `a_changed_read_page_sends_the_transaction_to_the_replay` thất bại ngay lần chạy đầu. Nếu không có test đó, giao dịch đọc 100, ghi ở lá khác, sẽ được nhận dù dòng nó đọc đã thành 110. Sửa: trong giao dịch lạc quan, `InRead` đọc qua `Recording` (một `PageRead` ghi lại id trang), và tập đó được trao cho `WriteTxn` lúc nâng cấp (`note_reads`). Giao dịch chỉ đọc vẫn là `ReadTxn`, nên vẫn không bị checkpoint làm hết hạn.

**Vì sao vẫn serializable.** Mọi thứ một câu lệnh thấy (kết quả, lỗi, trang nó sinh) đều là hàm của nội dung các trang nó đọc. Các trang đó giống hệt ở snapshot và ở lúc COMMIT. Vậy chạy lại ở lúc COMMIT sẽ cho cùng kết quả và cùng trang, tức nhận trang riêng cũng chính là chạy giao dịch tại điểm COMMIT. Điều này chỉ đúng vì lớp SQL chỉ đọc trang, không đọc `db_size` hay trạng thái nào khác của engine. Thêm một thứ như thế thì phải đưa nó vào phép kiểm.

**Giới hạn.** Kiểm theo trang thô hơn kiểm theo dòng. Hai `UPDATE` vào hai dòng cùng một lá vẫn phải chạy lại, dù không đụng nhau. Và mọi `INSERT` với id tăng dần đều rơi vào lá cuối, nên `txn` ở §5 gần như không bao giờ đi được đường này. Nó có ích khi giao dịch rải ra nhiều trang, như `UPDATE` một tài khoản ngẫu nhiên (§5.1).

## 3. Cái giá

- **CPU gấp đôi** khi có người commit trước và một trang giao dịch đã đụng bị đổi (§2.2): mỗi câu lệnh chạy hai lần. Lần thứ hai chạy dưới slot, nên một giao dịch dài (quét lớn) giữ slot lâu đúng bằng thời gian chạy lại nó. Vẫn tốt hơn giữ slot qua mạng, nhưng không miễn phí.
- **Lỗi đến muộn.** Trùng khóa với một giao dịch **chưa commit** không được báo ở `INSERT` (`23505`), mà ở COMMIT, dưới dạng `40001`. Ứng dụng phải thử lại cả giao dịch, giống SERIALIZABLE của PostgreSQL.
- **Kết quả không có thứ tự.** Một `SELECT` không `ORDER BY` có thể trả dòng theo thứ tự khác ở lần chạy lại (ví dụ nếu bảng thống kê mới làm planner đổi kế hoạch). Đó là "kết quả khác", nên có thể gây một `40001` thừa. An toàn, nhưng thừa.
- **Hàm không tất định.** loopdb chưa có `now()` hay `random()`. Nếu có, một kết quả chứa chúng sẽ luôn khác khi chạy lại (tức `40001` thừa). Một giá trị chỉ được ghi xuống mà không trả về thì vẫn hợp lệ: client không thấy nó.

Vì những điều trên, chế độ này là **tùy chọn** (`--optimistic-txn`, mặc định tắt). Giao dịch một writer không bao giờ trả `40001` ở COMMIT. Giao dịch lạc quan thì có thể.

## 4. So với các hệ thống khác

| | kiểm | ghi gì lúc COMMIT |
|---|---|---|
| PostgreSQL SERIALIZABLE (SSI) | phụ thuộc đọc-ghi giữa các giao dịch (khóa SIREAD) | phiên bản đã ghi |
| SQLite `BEGIN CONCURRENT` (nhánh riêng) | các trang đã đọc có bị đổi không | trang riêng |
| Hekaton, Silo | tập đã đọc (phiên bản dòng) | phiên bản riêng |
| FoundationDB | khoảng khóa đã đọc, ở resolver | các mutation |
| Calvin | không cần: thứ tự quyết định trước, mọi node chạy tất định | chạy lại theo thứ tự |
| loopdb | kết quả client thấy, bằng cách chạy lại | bản chạy lại (hay trang riêng nếu không ai chen) |

Cách của loopdb gần với việc "chạy lại tất định" của Calvin, nhưng chỉ khi cần, và kiểm bằng kết quả. Nó chấp nhận được nhiều lịch hơn kiểm theo trang, vì không cần biết giao dịch đã đọc những gì: cái client thấy là đủ. Nó chỉ làm được vì loopdb nhỏ: chạy lại một giao dịch dưới slot phải đủ rẻ, và câu lệnh phải tất định.

## 5. Kết quả

Đo trong QEMU như [kernel 03 §12](../kernel/03-ebpf-fsync-latency.md), bằng [groupcommit.sh](../../kernel/ebpf/test/groupcommit.sh) với `BENCH=server MODES="txn txn-opt pipeline batch"`. `txn-opt` là đúng client `txn` (ba message, mỗi message chờ câu trả lời trước), chạy với server `--optimistic-txn`. 4 lượt × 5 giây, đo xen kẽ. fsync của host lần này khoảng 6,5 ms. Số là trung vị.

| FS | conn | txn | **txn-opt** | pipeline | batch | commit/fsync (txn / txn-opt) | WAL lúc xong |
|---|---|---|---|---|---|---|---|
| virtio | 1 | 114 | 110 | 122 | 124 | 1,00 / 1,00 | 4,6 MiB |
| virtio | 8 | 634 | 564 | 547 | 559 | 3,98 / 3,99 | 3,8 MiB |
| virtio | 64 | 1.358 (p50 40,1 ms) | **2.558** (20,7 ms) | 3.160 | 2.990 | **9,1 / 24,8** | 4,5 MiB |
| RAM disk | 1 | 857 | 832 | 1.238 | 1.298 | 1 / 1 | 3,4 MiB |
| RAM disk | 8 | 1.932 | **2.887** | 3.552 | 3.562 | 1,00 / 1,14 | 3,5 MiB |
| RAM disk | 64 | 1.628 (p50 37,0 ms) | **3.272** (17,6 ms) | 3.593 | 3.476 | 1,00 / 1,22 | 5,4 MiB |

- **64 kết nối: gấp 1,9 lần trên virtio, gấp 2 lần trên RAM disk, mà client không đổi gì.** Nhóm lại to như `batch` (24,8 so với 9,1 commit mỗi fsync), và p50 giảm một nửa. Slot ghi không còn chờ mạng.
- **Vẫn kém `pipeline` 10–20%.** Khi có người commit trước, giao dịch chạy lại dưới slot: thêm một lần parse/plan/chạy `INSERT` (cỡ 0,1–0,3 ms dưới KASAN) trong đoạn tuần tự. `pipeline` không trả giá đó. Bài tập 2 (nhận trang riêng khi không trang nào bị đổi) là cách bớt nó.
- **1 và 8 kết nối trên virtio: không lợi.** Ở đó slot không phải nút cổ chai, fsync mới là. 8 kết nối còn chậm hơn một chút (564 so với 634), nhưng khoảng dao động chồng nhau (317–608 so với 330–689). Trên RAM disk thì slot là nút cổ chai ngay từ 8 kết nối, nên lợi ở đó: +49%.
- **`40001`: 5 lần trên khoảng 200.000 giao dịch `txn-opt`.** Mọi khóa đều khác nhau, nên lần chạy lại không bao giờ cho kết quả khác. Đó là những giao dịch đang đọc trang giữa chừng `INSERT` thì một checkpoint làm snapshot của chúng hết hạn (§2.1).
- **WAL lúc xong: 3–5 MiB**, như các kiểu khác. Trước khi sửa lỗi 2 ở §2.1 thì là 74–100 MiB.

### 5.1. `UPDATE` một tài khoản ngẫu nhiên: kiểm theo trang có đáng không

`txn` ở trên luôn chèn vào lá cuối, nên 97% commit phải chạy lại. Để thử §2.2 cần một tải rải ra nhiều trang. `loopdb-pgbench --mode update` giống giao dịch TPC-B của pgbench: `BEGIN`, rồi `UPDATE accounts SET abalance = abalance + d WHERE aid = <ngẫu nhiên>`, rồi `COMMIT`, ba message như `txn`. Bảng có 20.000 dòng khoảng 100 byte (khoảng 500 lá), tạo bằng `--setup --accounts 20000`.

So sánh A/B trên cùng tải. `update-optr` là server `--optimistic-txn --optimistic-replay-only`, tức tắt kiểm theo trang (`Options::optimistic_page_check`, chỉ để đo). `update-opt` là đầy đủ. Số cuối dòng lấy từ `SHOW loopdb_optimistic` (mới, riêng của loopdb). 5 lượt × 5 giây, đo xen kẽ, fsync của host ~7–10 ms.

| FS | conn | một writer | chỉ chạy lại | **kiểm trang** | commit/fsync | không đổi / kiểm trang / chạy lại |
|---|---|---|---|---|---|---|
| virtio | 8 | 308 | 387 | 372 | 3,99 | 27% / 72% / 0% |
| virtio | 64 | 803 (p50 71,9 ms) | 1.590 (30,5 ms) | **1.763** (28,0 ms) | 8,2 → 24,2 | 4% / 93% / 3% |
| RAM disk | 8 | 1.129 | 2.026 | 2.124 | 1,15 | 3% / 96% / 1% |
| RAM disk | 64 | 1.014 | 2.024 | 2.101 | 1,26 | 3% / 82% / 14% |

- **Giao dịch lạc quan gấp đôi một writer** (803 → 1.763 trên virtio, 1.014 → 2.101 trên RAM disk), như với `txn`.
- **Kiểm theo trang bỏ được gần hết các lần chạy lại.** 93–96% commit được nhận nhờ kiểm trang. Số phải chạy lại tăng khi có nhiều kết nối: ở 64 kết nối trên RAM disk, mỗi giao dịch có khoảng 64 commit chen vào trong lúc nó mở. Với 500 lá, xác suất một trong số đó trùng lá của nó là cỡ 64/500 ≈ 12%, và đo được 14%.
- **Nhưng throughput chỉ tăng thêm 4–11%.** Chạy lại một `UPDATE` một dòng vốn đã rẻ, nên bớt nó không thay đổi mấy. Cái đắt là giữ slot qua mạng, và chế độ lạc quan đã bỏ được cái đó ở cả hai phiên bản. Kiểm theo trang sẽ đáng hơn với giao dịch dài (nhiều câu lệnh, hay một quét lớn), vì lúc đó chạy lại giữ slot lâu.
- **0 xung đột thật.** Số dư thay đổi, nhưng mỗi giao dịch chỉ cho client thấy `UPDATE 1`, nên chạy lại luôn ra cùng kết quả. 3–7 lần `40001` mỗi cấu hình đến từ snapshot hết hạn (40–57 lần hết hạn), không phải từ xung đột.

### 5.2. Kiểm theo dòng có đáng không: đo thời gian trong slot trước

Bước tiếp theo tự nhiên là kiểm theo **dòng**: hai giao dịch sửa hai dòng khác nhau trên cùng một lá sẽ không phải chạy lại. Nhưng trước khi làm, cần đo xem chạy lại chiếm bao nhiêu thời gian giữ slot. Cách đo: tạm gắn bộ đếm thời gian vào `commit_optimistic` (đã gỡ ra sau khi đo), 64 kết nối, 5 giây, đơn vị ms:

| | giữ slot | ghi WAL | checkpoint trong slot | chạy lại |
|---|---|---|---|---|
| RAM disk, `update-opt` | 3.917 | 2.679 (68%) | 514 | 102 (2,6%) |
| virtio, `update-opt` | 2.841 | 1.512 (53%) | 636 + 229 chờ fsync | 15 (0,5%) |
| RAM disk, `txn-opt` | 4.134 | 3.284 (79%) | 158 | 290 (7%) |

Vậy kiểm theo dòng chỉ có thể lấy lại tối đa 2,5–7% thời gian slot, tức chính phần chạy lại. Phần lớn nằm ở `append_txn`, và trong đó không phải `pwrite` mà là **checksum**. Mỗi trang 8 KiB được băm CRC32 hai lần, cả hai theo từng byte: một lần để niêm trang (`Page::seal`, băm `buf[4..]`), một lần cho checksum frame WAL (header 16 byte, rồi cả trang).

Có hai thay đổi, và định dạng trên đĩa giữ nguyên:

1. **CRC32 nhanh hơn: slicing-by-8** ([crc32.rs](../../loopdb/src/crc32.rs)). Bảng `TABLES[k][i]` là CRC của byte `i` theo sau bởi `k` byte 0. Mỗi 8 byte được xử lý bằng 8 lần tra bảng độc lập rồi XOR lại, thay vì 8 lần tra nối tiếp nhau (lần sau chờ kết quả lần trước). Đây là thuật toán của Intel, cũng có trong zlib và Linux. Đo trên máy dev: 32 µs → 11,4 µs mỗi trang 8 KiB. Lệnh `crc32` của SSE4.2 không dùng được, vì nó tính CRC32C (đa thức Castagnoli), khác với CRC32 của zlib mà file đang dùng.
2. **Băm trước khi lấy slot.** Checksum frame không nối chuỗi: nó chỉ phụ thuộc header của frame đó (page id, dấu commit, salt) và trang. Vì vậy có thể tách làm đôi: `crc(header ‖ trang) = combine(crc(header), crc(trang))`. `combine` là phép biến đổi tuyến tính trên GF(2): đẩy 8 KiB byte 0 qua thanh ghi CRC tương đương nhân với một ma trận 32×32 bit. Ma trận đó tính một lần bằng bình phương liên tiếp (như `crc32_combine` của zlib), rồi mỗi lần nối tốn nhiều nhất 32 phép XOR, đo được 84 ns. `commit_optimistic` giờ niêm trang và băm trang **trước** `begin_write` (`seal_pages`, `Page::seal_with_crc`, dùng cùng một lượt băm cho cả hai checksum). Trong slot chỉ còn băm 16 byte header và nối. Nếu giao dịch phải chạy lại thì phần băm trước bị bỏ, và bản chạy lại tự băm trong slot như trước.

Có một lỗi suýt lọt ở đây. `unchanged_since_snapshot` kiểm các trang đã ghi qua khóa của `dirty`. Sau khi `seal_pages` dời trang sang `sealed`, `dirty` rỗng, và phép kiểm đó âm thầm thành "không ghi trang nào". Bản sửa là kiểm cả `dirty` lẫn `sealed`. Mutant bỏ phần `sealed` không bị test nào giết, vì trang đã ghi luôn nằm trong tập đã đọc (muốn sửa một dòng phải đọc lá của nó), còn trang cấp phát mới thì điều kiện "cùng cấp phát" đã bắt. Bỏ cả hai điều kiện thì có test chết, giống §2.2.

**Đo A/B (đã sửa).** Bảng A/B công bố lần đầu ở đây là **sai**. Bản "trước" thật ra là một binary cũ có gắn bộ đếm tạm. Script đo giải nén hai cây nguồn vào cùng một thư mục build và giữ mtime, và cargo, vốn chỉ xét mtime, đã dùng lại binary cũ. Chi tiết ở [loopdb 03 §5.1](03-wal-and-recovery.md). Đo lại sạch: mỗi bản build trong thư mục riêng, in sha256 của binary trước khi đo. QEMU, 64 kết nối, 2 lượt × 5 giây, commit/s (min–max):

| FS | kiểu | `2fa0cb0` (trước) | `6f74415` (§5.2) | `78b6624` (§5.3) |
|---|---|---|---|---|
| RAM disk | `update-opt` | 2.904 (2.610–3.197) | 3.323 (3.171–3.475) | 3.384 (3.025–3.742) |
| RAM disk | `txn-opt` | 3.169 (3.117–3.221) | 3.364 (3.157–3.572) | 3.734 (3.719–3.748) |
| RAM disk | `txn` (một writer) | 1.744 | 1.854 | 1.950 |
| virtio | `update-opt` | 1.327 (1.247–1.407) | 1.284 (1.226–1.343) | 1.306 (1.241–1.372) |
| virtio | `txn-opt` | 1.478 | 1.405 | 1.386 |
| virtio | `txn` | 1.364 | 1.198 | 1.302 |

- **RAM disk:** có xu hướng tăng (`update-opt` +14%), nhưng nhỏ hơn nhiễu. Giữa các lần chạy nối tiếp nhau, nhiễu khoảng ±30%: `78b6624` và `5230aeb` có code loopdb y hệt nhau, mà `txn-opt` cho 3.734 và 2.602. Con số +40% đã công bố là sai.
- **virtio:** không đổi. `fdatasync` mất 16–19 ms và chiếm gần hết thời gian commit.
- Vậy §5.2 **không chứng minh được** là tăng throughput. Thứ nó chắc chắn làm được là bớt CPU trong slot (checksum 32 → 11,4 µs mỗi trang, và việc băm chuyển ra ngoài slot). Phần slot còn lại bị `pwrite` và việc WAL lớn dần chiếm chỗ, xem §5.3 và [loopdb 03 §5.1](03-wal-and-recovery.md).
So với kiểm theo dòng: cả hai hướng đều nhỏ hơn nhiễu khi đo bằng commit/s. Kiểm theo dòng vẫn là một bài tập (xem bài 2), và sẽ đáng khi bản chạy lại đắt, như giao dịch có nhiều câu lệnh hay một lần quét lớn.

### 5.3. CRC bằng PCLMULQDQ: nhanh 20 lần, commit/s không đo được khác biệt

Bài tập 5 ở cuối bài, đã làm. CPU x86-64 từ 2010 có lệnh `PCLMULQDQ`: nhân hai số 64 bit **không nhớ**, tức nhân hai đa thức trên GF(2). CRC chính là phần dư của thông điệp (xem như một đa thức) khi chia cho đa thức P. Vì vậy có thể "gấp" (fold) thông điệp:

- Giữ 64 byte trong bốn thanh ghi 128 bit.
- Đẩy một khối 128 bit tới trước 512 bit tương đương nhân nó với x^512 mod P. Tách khối làm hai nửa 64 bit, nhân mỗi nửa với một hằng số 33 bit đã tính sẵn (một lệnh `PCLMULQDQ`), rồi XOR cả hai tích vào khối nằm 64 byte sau.
- Phép nhân thường chậm vì phải lan số nhớ. Trên GF(2) không có số nhớ, nên mỗi lần gấp 16 byte chỉ tốn hai phép nhân và hai XOR, với bốn chuỗi độc lập chạy song song.
- Cuối cùng gấp bốn thanh ghi thành một, rồi xuống 64 bit, 32 bit, và dùng rút gọn Barrett để ra phần dư.

Các hằng số lấy từ bài báo của Intel (Gopal và cộng sự, 2009), và là cùng các hằng số Linux dùng trong `crc32-pclmul_asm.S`. Chúng trông như bị đảo bit và dịch một bit, vì CRC của zlib đọc bit thấp trước ("reflected"). Code nằm ở [crc32.rs](../../loopdb/src/crc32.rs), module `clmul`. Có kiểm `is_x86_feature_detected!` lúc chạy. Đầu vào dưới 64 byte và phần lẻ dưới 16 byte vẫn đi qua bảng slicing-by-8, và CPU không có lệnh này cũng vậy.

Đo trên máy dev, mỗi trang 8 KiB:

| | từng byte | slicing-by-8 | **PCLMULQDQ** |
|---|---|---|---|
| µs / 8 KiB | 30–32 | 11,9 | **0,54–0,59** (khoảng 14 GB/s) |

A/B công bố lần đầu ở đây (3.593 → 3.769 commit/s) gần như chắc chắn là so một binary với chính nó, do cùng lỗi build ở §5.2. Số đo lại nằm ở bảng §5.2, cột `78b6624`: trên RAM disk 3.323 → 3.384 (`update-opt`) và 3.364 → 3.734 (`txn-opt`), trên virtio không đổi. Tất cả đều trong mức nhiễu.

Lý do: sau §5.2, trên đường nhanh, CRC của trang đã nằm **ngoài** slot. Gắn lại bộ đếm tạm (đã gỡ), 64 kết nối, 5 giây, đơn vị ms. Lần đó không in sha256 của binary, nhưng cột "niêm trang trong slot" chỉ còn 2–20 ms, tức đúng là code sau §5.2:

| | giữ slot | ghi WAL | checkpoint trong slot | chạy lại | niêm trang trong slot | cập nhật index + cache |
|---|---|---|---|---|---|---|
| RAM disk, `update-opt` | 3.635 | 2.650 | 586 | 89 | **3** | 120 |
| RAM disk, `txn-opt` | 3.692 | 2.854 | 271 | 306 | 20 | 110 |
| virtio, `update-opt` | 2.113 | 1.051 | 896 | 9 | 2 | 40 |

Phần "ghi WAL" vẫn lớn nhất, nhưng giờ nó chỉ còn là lệnh `pwrite`. fsync chạy trên file handle riêng (`wal_sync`) và không giữ mutex của WAL. Dù vậy, một `pwrite` 8–24 KiB tốn trung bình ~130 µs trên RAM disk và ~90 µs trên virtio. Việc chép dữ liệu thì chỉ cỡ vài µs. Giả thuyết lúc đó: fsync của ext2 giữ khóa inode mà `write` cũng cần, còn ext4 thì bị chặn ở journal. [kernel 03 §15](../kernel/03-ebpf-fsync-latency.md) đo bằng eBPF và cho thấy giả thuyết này sai. fsync của ext2 trong 6.12 không lấy khóa inode, và một fsync chạy song song chỉ thêm 3–20%. Cái đắt là làm file lớn ra: `pwrite` ghi đè lên block đã có tốn 7–9 µs, còn ghi nối vào cuối tốn 30–90 µs. `Wal::reset` cắt WAL về 0 byte, nên mỗi thế hệ WAL lại phải cấp phát block từ đầu. Đã sửa ở [loopdb 03 §5.1](03-wal-and-recovery.md): reset giữ file, và commit/s tăng ×1,7 trên RAM disk và ×2,6 trên virtio. Trên virtio, phần lớn mức tăng đến từ `fdatasync` (18 → 5 ms), vì ghi đè không làm ext4 phải commit journal.

Bài học giống §5.2: **tăng tốc đúng phần đang chậm trước, rồi mới tối ưu tiếp.** Sau §5.2, CRC không còn là phần chậm. PCLMULQDQ vẫn được giữ lại: bản chạy lại (7% giao dịch `txn-opt` trên RAM disk có 20 ms niêm trang trong slot), checkpoint, và việc đọc trang từ đĩa (`Page::verify`) đều nhanh hơn, và CPU rảnh hơn cho các kết nối khác.

## 6. Kiểm chứng

- 19 test trong [optimistic.rs](../../loopdb/tests/optimistic.rs). 6 test mới cho §2.2: lá khác nhau thì không chạy lại; trang đã đọc bị đổi thì đi chạy lại; write skew (hai bác sĩ trực) bị từ chối; cả hai cùng cấp phát trang; giữ kích thước database mới nhất; WAL reset kể từ snapshot. Ba test cuối kiểm checkpoint: giao dịch lạc quan đang mở không chặn reset WAL, nhưng đọc trên snapshot đã hết hạn thì nhận `40001`, và reader thường vẫn chặn reset như trước. Thêm `a_checkpoint_blocked_by_a_reader_is_not_retried_at_every_commit` trong [snapshots.rs](../../loopdb/tests/snapshots.rs).
- Mười test đầu: hai session trong một thread cho từng kiểu xen kẽ chính xác. Test cuối cho 8 thread cùng đọc-sửa-ghi một số dư, mỗi lần `SELECT` rồi `UPDATE` với giá trị do client tính, thử lại khi gặp `40001`. Số dư cuối phải đúng 100 + 8 × 25, tức không mất lần cộng nào. Số `40001` phải bằng `optimistic_conflicts`.
- 1 test giao thức ([pgwire.rs](../../loopdb/tests/pgwire.rs)): hai kết nối cùng ghi trong giao dịch mở mà không chờ nhau, và `40001` cho khóa trùng.
- Mutation cho §2.2: 6/6 sau khi thêm test. Lần đầu 3/6: hai điều kiện "cùng cấp phát" và "trang đã ghi có frame mới" che cho nhau (bỏ cả hai thì bị giết), còn "WAL reset" cần một test mới, trong đó lần reset xảy ra **sau** commit cuối cùng đụng tới trang.
- Cho §5.2: test [crc32.rs](../../loopdb/src/crc32.rs) so slicing-by-8 với định nghĩa từng byte (mọi độ dài 0–63, 255, 1000, 4096, 8191–8193, ba vị trí bắt đầu khác nhau), và so `Combiner` với CRC của chuỗi ghép. Test `seal_with_crc` trong page.rs. `frames_checksummed_outside_the_slot_are_recovered`: ba commit theo ba đường (không đổi, kiểm trang, chạy lại), chép file database và WAL khi database còn mở (như sau một lần crash), rồi mở bản chép và kiểm dữ liệu. Mutation: sai độ dài khi nối (3 test chết), `seal_with_crc` trả CRC chưa nối (3), đổi một bảng slicing (9). Mutant "bỏ `sealed` khỏi tập đã ghi" sống sót vì được điều kiện khác che, xem §5.2.
- Cho §5.3: `clmul_matches_the_definition` so PCLMULQDQ với định nghĩa, với mọi độ dài 64–399 (vòng 64 byte, đuôi 16 byte, phần lẻ cho bảng), 1000, 4096, 8192, 8208 và 65543, ba vị trí bắt đầu, và một trạng thái khác trạng thái đầu. Test slicing-by-8 giờ gọi thẳng `update_portable`, vì `hash` đi qua PCLMULQDQ với đầu vào dài. Mutation 7/7: đổi một bit của từng hằng số K1, K4, K5, mu, sai `imm` ở bước gấp 128 → 64 bit, bỏ đuôi 16 byte, bỏ qua trạng thái đầu vào.
- Mutation 12/12 cho phần còn lại. Chín mutant về giao dịch lạc quan (chi tiết bên dưới), và ba về checkpoint: không bao giờ làm hết hạn, không kiểm epoch, và đếm giao dịch lạc quan như reader thường. Mutant "không bao giờ làm hết hạn" đáng chú ý: WAL **vẫn reset**, vì checkpoint đã bỏ qua `spec_readers`. Reset đó không an toàn, và chỉ test đọc trên snapshot hết hạn bắt được, vì lần đọc đó trả về dòng từ file chính đã mới hơn. Chín mutant về giao dịch lạc quan:
  - không so digest;
  - luôn hay không bao giờ nhận trang riêng;
  - không ghi lại các lần đọc;
  - bỏ dòng khỏi digest, ở cả hai lần chạy;
  - ghi tiếp trên snapshot mới nhất;
  - không chốt chế độ ở BEGIN;
  - coi lỗi khi chạy lại là thành công.

  Mutant "bỏ dòng khỏi digest" lúc đầu chỉ bỏ ở lần chạy đầu. Nó chết vì `40001` thừa, không phải vì lỗi bị bỏ sót. Bản bỏ ở cả hai lần chạy mới thực sự kiểm được nguy cơ: nó bị 3 test giết.

## Câu hỏi tự kiểm tra

1. Vì sao kiểm theo trang hủy gần như mọi cặp `INSERT` chồng nhau trong bài đo của kernel 03, còn kiểm theo kết quả thì không?
2. `UPDATE acct SET bal = bal + 20` được chạy lại trên một số dư đã đổi, và commit. `UPDATE acct SET bal = 120` sau `SELECT bal` thì bị `40001`. Điều gì khác nhau giữa hai trường hợp, nhìn từ phía client?
3. Nếu giao dịch đọc rồi mới ghi, vì sao trang riêng phải nằm trên snapshot của lần đọc? Viết thứ tự các bước làm mất một cập nhật nếu lấy snapshot mới nhất.
4. Giao dịch lạc quan không giữ slot. Vậy cái gì ngăn checkpoint xóa các frame WAL mà nó vẫn đang đọc?
5. Vì sao bản chạy lại bị từ chối vẫn phải chờ fsync (`rollback`) trước khi trả `40001`?
6. Một `SELECT ... LIMIT 1` không `ORDER BY` trong giao dịch lạc quan có thể gây `40001` dù không ai đổi dữ liệu nó đọc. Khi nào? Có sửa được mà vẫn an toàn không?

7. Checksum frame WAL là `crc(header ‖ trang)`. Vì sao tính được `crc(trang)` trước khi lấy slot, còn `crc(header)` thì phải đợi tới lúc có slot? Nếu checksum frame được nối chuỗi (mỗi frame băm cả checksum của frame trước, như WAL của SQLite), thì còn tách được không?
8. Bảng A/B đầu tiên của §5.2 sai, vì cargo dùng lại binary cũ. Dấu hiệu nào trong log lẽ ra phải làm bạn nghi ngờ ngay? Cần những bước nào để một phép đo A/B chắc chắn đang so hai binary khác nhau?
9. PCLMULQDQ làm CRC nhanh 20 lần (§5.3), nhưng commit/s không đổi. Bảng giữ slot nào đã cho đủ thông tin để đoán trước điều đó? Nếu đo lại bảng đó trước khi viết code, bạn có làm §5.3 không, và vì sao vẫn có thể đáng làm?

## Bài tập

1. **Giữ dòng thay vì digest** khi kết quả nhỏ, và chỉ băm khi lớn. Đo bộ nhớ và CPU so với băm luôn.
2. **Nhận trang riêng cả khi có người commit trước.** (Đã làm: §2.2 và §5.1.) Tiếp theo: kiểm theo **dòng** thay vì theo trang. (Đo ở §5.2: hiện chỉ lấy lại được tối đa 2,5–7% thời gian slot.) Ghi lại khóa đã đọc, đã ghi, và các khoảng đã quét (để bắt dòng ma), rồi so với các khóa mà các commit sau snapshot đã đổi. Cần giữ gì cho mỗi commit, và giữ bao lâu?
3. **`now()`**: thêm hàm thời gian. Nó nên lấy giá trị lúc BEGIN, lúc câu lệnh chạy, hay lúc COMMIT, để chạy lại cho cùng kết quả?
4. **Thử lại ở server.** Với giao dịch gửi trọn trong một message (`batch`), server có thể tự chạy lại khi gặp `40001`, vì client chưa thấy gì. Với `txn` thì không. Vì sao?
5. **CRC bằng PCLMULQDQ.** Viết CRC32 bằng "folding" với lệnh nhân không nhớ (`std::arch::x86_64::_mm_clmulepi64_si128`, có kiểm `is_x86_feature_detected!`), như zlib-ng hay Linux `crc32-pclmul`. Nó thường nhanh hơn slicing-by-8 vài lần. Đo lại §5.2: thời gian slot còn lại nằm ở đâu? (Đã làm: §5.3. Nhanh 20 lần, commit/s không đổi, vì phần còn lại là `pwrite`. Nguyên nhân `pwrite` chậm được tìm ra ở kernel 03 §15 và sửa ở loopdb 03 §5.1.)
