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

## 3. Cái giá

- **CPU gấp đôi** khi có người commit trước: mỗi câu lệnh chạy hai lần. Lần thứ hai chạy dưới slot, nên một giao dịch dài (quét lớn) giữ slot lâu đúng bằng thời gian chạy lại nó. Vẫn tốt hơn giữ slot qua mạng, nhưng không miễn phí.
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

## 6. Kiểm chứng

- 13 test trong [optimistic.rs](../../loopdb/tests/optimistic.rs). Ba test cuối kiểm checkpoint: giao dịch lạc quan đang mở không chặn reset WAL, nhưng đọc trên snapshot đã hết hạn thì nhận `40001`, và reader thường vẫn chặn reset như trước. Thêm `a_checkpoint_blocked_by_a_reader_is_not_retried_at_every_commit` trong [snapshots.rs](../../loopdb/tests/snapshots.rs).
- Mười test đầu: hai session trong một thread cho từng kiểu xen kẽ chính xác. Test cuối cho 8 thread cùng đọc-sửa-ghi một số dư, mỗi lần `SELECT` rồi `UPDATE` với giá trị do client tính, thử lại khi gặp `40001`. Số dư cuối phải đúng 100 + 8 × 25, tức không mất lần cộng nào. Số `40001` phải bằng `optimistic_conflicts`.
- 1 test giao thức ([pgwire.rs](../../loopdb/tests/pgwire.rs)): hai kết nối cùng ghi trong giao dịch mở mà không chờ nhau, và `40001` cho khóa trùng.
- Mutation 12/12. Chín mutant về giao dịch lạc quan (chi tiết bên dưới), và ba về checkpoint: không bao giờ làm hết hạn, không kiểm epoch, và đếm giao dịch lạc quan như reader thường. Mutant "không bao giờ làm hết hạn" đáng chú ý: WAL **vẫn reset**, vì checkpoint đã bỏ qua `spec_readers`. Reset đó không an toàn, và chỉ test đọc trên snapshot hết hạn bắt được, vì lần đọc đó trả về dòng từ file chính đã mới hơn. Chín mutant về giao dịch lạc quan:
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

## Bài tập

1. **Giữ dòng thay vì digest** khi kết quả nhỏ, và chỉ băm khi lớn. Đo bộ nhớ và CPU so với băm luôn.
2. **Nhận trang riêng cả khi có người commit trước**, nếu không trang nào giao dịch đã đọc hay ghi bị đổi (theo `State.index`). Lúc đó không cần chạy lại. Ghi lại tập trang đã đọc trong `WriteTxn::page`. Bao nhiêu phần trăm giao dịch ở §5 đi được đường này?
3. **`now()`**: thêm hàm thời gian. Nó nên lấy giá trị lúc BEGIN, lúc câu lệnh chạy, hay lúc COMMIT, để chạy lại cho cùng kết quả?
4. **Thử lại ở server.** Với giao dịch gửi trọn trong một message (`batch`), server có thể tự chạy lại khi gặp `40001`, vì client chưa thấy gì. Với `txn` thì không. Vì sao?
