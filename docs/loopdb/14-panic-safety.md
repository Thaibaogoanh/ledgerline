# loopdb 14: Panic khi đang giữ khóa — dừng hẳn, khởi động lại, khôi phục

[Mục lục tài liệu](../README.md) · [loopdb 10: fuzzing](10-fuzzing.md) · [loopdb 11: group commit](11-group-commit.md) · [loopdb 09: mô phỏng mất điện](09-power-loss.md)

Code: [db.rs `lock`, `Critical`, `is_broken`](../../loopdb/src/db.rs), [pgwire.rs `serve`](../../loopdb/src/pgwire.rs), [session.rs](../../loopdb/src/sql/session.rs), test [panic_safety.rs](../../loopdb/tests/panic_safety.rs) và `server_stops_when_the_database_breaks` trong [pgwire.rs](../../loopdb/tests/pgwire.rs).

## 1. Lỗi

[loopdb 10](10-fuzzing.md) đã ghi rủi ro này: panic khi đang giữ một `Mutex` của database thì mutex bị *poison*. Test tái hiện, chạy trên code **trước khi sửa**, cho thấy hậu quả rõ ràng. Cho panic bắn đúng lúc checkpoint reset WAL (đang giữ `state`, `wal`, `wal_gen`):

```
thread 'repro_poison' panicked at tests\panic_safety.rs:40:17:
injected panic in the WAL reset
thread 'repro_poison' panicked at src\db.rs:342:40:
called `Result::unwrap()` on an `Err` value: PoisonError { .. }
put after panic: Err(Any { .. })        ← ghi: panic
read after panic: None                  ← đọc: panic
```

Từ lúc đó **mọi** câu lệnh, của mọi kết nối, đều panic, mãi mãi. Tệ hơn cả là server vẫn sống: vẫn nghe cổng, vẫn nhận kết nối, rồi đóng từng kết nối khi thread của nó panic. Supervisor (systemd, Docker, Kubernetes) thấy process còn chạy nên không khởi động lại. Đây là kiểu hỏng khó phát hiện nhất: không chết hẳn, cũng không làm được gì.

## 2. Vì sao không chỉ "bỏ qua poison"

Rust cho lấy lại dữ liệu từ mutex bị poison (`PoisonError::into_inner`), và `parking_lot` thì không có poison. Nhưng poison báo một sự thật: một thread đã dừng **giữa chừng** khi đang sửa dữ liệu chung. Ví dụ trong `checkpoint_locked`, panic có thể xảy ra sau khi WAL đã bị cắt nhưng trước khi `index` được xóa. Khi đó `index` vẫn chỉ tới những frame không còn tồn tại, và người đọc sau sẽ nhận trang sai mà không có lỗi nào. Bỏ qua poison là đổi một database dừng lại thành một database trả kết quả sai.

PostgreSQL gặp đúng bài toán này. Một backend crash thì postmaster coi bộ nhớ dùng chung là không còn tin được: nó ngắt **mọi** kết nối (`57P02`, "terminating connection because of crash of another server process"), chạy crash recovery từ WAL, rồi mới nhận kết nối lại (`restart_after_crash`). loopdb là một process nhiều thread, không có postmaster đứng ngoài, nên bản tương đương là process **thoát** để supervisor khởi động lại. Khởi động lại thì an toàn: chaos test ([ledger 03](../ledger/03-chaos-testing.md)) và mô phỏng mất điện ([loopdb 09](09-power-loss.md)) đã chứng minh mở lại sau `kill -9` giữ đủ mọi commit đã xác nhận.

## 3. Thiết kế: "hỏng" phải chính xác, không quơ đũa cả nắm

Một panic **không** làm hỏng database nếu nó không để lại dữ liệu chung sửa dở. Chia ba trường hợp:

| Panic xảy ra khi | Dữ liệu chung | Kết quả |
|---|---|---|
| Đang giữ một mutex của database | Có thể sửa dở | Mutex bị poison → `is_broken()` = true |
| Đang fsync group commit (`syncing` = true, không giữ mutex) | Cờ `syncing` kẹt ở true, mọi follower chờ mãi | Guard `Critical` đặt cờ `broken` và đánh thức người chờ |
| Bên trong giao dịch, ngoài các chỗ trên (bug ở executor, ở code gọi) | Không đụng tới: trang sửa nằm riêng trong `WriteTxn` | Chỉ giao dịch đó rollback; `Drop` trả snapshot và writer slot; database chạy tiếp |

Vì sao chỉ cần **một** guard `Critical`: mọi thay đổi khác lên dữ liệu chung đều nằm trong một mutex, và panic ở đó tự poison mutex. Lúc đầu tôi đặt guard ở ba chỗ (commit, checkpoint, fsync), rồi rà lại từng chỗ:

- **Commit:** từ lúc append vào WAL đến lúc ghi index, mọi bước đều chạy dưới mutex `wal` hoặc `state`. Đoạn hở giữa hai khóa không có lệnh nào có thể panic.
- **Checkpoint chép trang vào file chính:** panic ở đây không để lại gì sai. `backfilled` chưa tăng nên lần checkpoint sau chép lại, và người đọc vẫn tìm trang qua `index` chứ không qua bản cũ trong cache. Test `a_panic_in_a_checkpoint_copy_is_not_fatal` cho panic ở đúng fsync file chính: database **không** hỏng, checkpoint sau chạy xong, mở lại còn đủ dữ liệu.

Nên hai guard đó bị bỏ. Guard thừa nghe thì "an toàn hơn", nhưng nó biến những panic vô hại thành một lần khởi động lại cả server.

```rust
pub fn is_broken(&self) -> bool {
    i.broken.load(SeqCst)            // guard Critical (fsync group commit)
        || i.state.is_poisoned() || i.wal.is_poisoned()
        || i.writer_busy.is_poisoned() || i.wal_gen.is_poisoned()
        || i.cache.is_poisoned()
}
```

## 4. Database hỏng thì làm gì

| Ai | Trước | Sau |
|---|---|---|
| `begin_write`, `commit` | Panic `PoisonError` | `Error::Broken`. `commit` kiểm tra **trước khi** ghi WAL: nếu không, giao dịch mà client đã nhận lỗi sẽ được recovery phát lại thành đã commit |
| Follower đang chờ fsync của leader đã chết | Chờ vô hạn | Được đánh thức (`notify_all`), trả `Error::Broken`. Chờ có hạn 100 ms rồi xem lại cờ, phòng trường hợp bắt đầu chờ ngay sau lần đánh thức |
| `Session` (mọi câu SQL, kể cả `Describe`) | Panic, kết nối đứt | `57P02 crash_shutdown`, cùng mã với PostgreSQL |
| `Drop` của `ReadTxn`/`WriteTxn` | Panic trong `Drop`; nếu đang unwind thì panic chồng panic, process **abort** | Bỏ qua khi mutex bị poison (database đằng nào cũng phải mở lại) |
| Code đọc thẳng dữ liệu bị poison | `PoisonError { .. }` | Panic kèm câu chỉ dẫn: "database must be restarted … reopening recovers every acknowledged commit from the WAL" |
| Server | Sống mãi, nhận rồi đóng từng kết nối | `serve` trả lỗi, `loopdb-server` thoát với mã khác 0 |

**Đánh thức vòng `accept`.** `serve` bị chặn trong `accept()` nên không tự thấy cờ hỏng. Thread kết nối vừa panic (đã bắt bằng `catch_unwind`) sẽ kiểm tra `is_broken()`, và nếu hỏng thì tự **kết nối tới chính listener**. `accept` trả về, vòng lặp xem cờ rồi thoát. Nếu nghe trên `0.0.0.0` thì gõ vào `127.0.0.1`, vì địa chỉ wildcard không kết nối tới được trên mọi hệ điều hành. Cách khác là đặt timeout cho `accept` hoặc dùng `select`, nhưng sẽ thêm độ trễ hoặc code riêng cho từng hệ điều hành.

**Chạy dưới supervisor.** Server dừng là để có người khởi động lại: `Restart=on-failure` (systemd), `restart: on-failure` (Docker Compose), hoặc pod Kubernetes (mặc định đã khởi động lại).

## 5. Kiểm chứng

Panic được bơm qua hook fsync có sẵn ([loopdb 09](09-power-loss.md), [loopdb 11](11-group-commit.md)), nên bắn đúng điểm cần thử chứ không trông vào may rủi.

| Test | Bơm panic ở | Kiểm tra |
|---|---|---|
| `a_panic_while_holding_a_lock_breaks_the_database` | fsync reset WAL (giữ 3 khóa) | `is_broken`; ghi → `Error::Broken`; SQL → `57P02`; `Drop` của reader mở từ trước không panic; mở lại: dữ liệu còn đủ, ghi được |
| `a_panic_inside_a_transaction_only_rolls_it_back` | code gọi, đang giữ snapshot và writer slot | **không** hỏng; snapshot và slot được trả; thay đổi dở không thấy |
| `a_panic_in_a_checkpoint_copy_is_not_fatal` | fsync file chính của checkpoint | **không** hỏng; checkpoint sau reset được WAL; mở lại còn đủ dữ liệu |
| `a_leader_that_panics_in_fsync_does_not_strand_its_followers` | fsync group commit của leader | follower trả `Error::Broken` thay vì chờ mãi; giao dịch bắt đầu trước khi hỏng và commit sau đó bị từ chối **không** ghi frame nào |
| `server_stops_when_the_database_breaks` (qua TCP) | fsync reset WAL trong một kết nối | kết nối đó bị đóng; `serve` trả lỗi; kết nối khác đang mở nhận `57P02` |

**Mutation: 10/10 bị bắt.** Các đột biến: `begin_write` bỏ qua cờ hỏng, `Drop` panic khi gặp poison, follower bỏ qua cờ hỏng, bỏ guard quanh fsync, guard không đặt cờ, `commit` vẫn append khi đã hỏng, `is_broken` không xét poison, server vẫn nhận kết nối, bỏ cú gõ đánh thức `accept`, `Session` bỏ qua cờ hỏng.

Hai đột biến tôi biết là **sẽ sống** nên không tính:

- Guard không `notify_all`: follower vẫn tỉnh sau tối đa 100 ms nhờ chờ có hạn. `notify_all` chỉ để tỉnh ngay.
- `is_broken` bỏ một trong năm mutex: trong test, cả ba khóa bị poison cùng lúc.

## 6. Giới hạn

- Database hỏng thì **cả** server dừng, kể cả các kết nối chỉ đọc. Đây là cái giá của mô hình một process: PostgreSQL cũng ngắt mọi kết nối khi một backend crash.
- Bản thân loopdb không tự khởi động lại, mà trông vào supervisor. Tự mở lại database trong cùng process (như `restart_after_crash`) thì phải chờ mọi thread thả `Arc<Inner>`, mà một thread đang kẹt thì không bao giờ thả.
- Dùng thư viện loopdb trực tiếp (không qua server) thì `begin_read` trên database hỏng vẫn panic, chỉ là có câu chỉ dẫn. Đổi chữ ký sang `Result` sẽ phải sửa 19 chỗ gọi; `Session` đã kiểm tra trước nên client SQL không gặp trường hợp này.
- Panic trong `Drop` của chính loopdb khi đang unwind vẫn abort process. Đó là luật của Rust; `Drop` của loopdb đã được viết để không panic.

## Câu hỏi tự kiểm tra

1. Vì sao `parking_lot::Mutex` (không có poison) không giải quyết được lỗi này mà chỉ giấu nó đi?
2. Panic giữa lúc chép trang vào file chính không làm hỏng database. Vì sao panic giữa lúc **reset** WAL lại làm hỏng?
3. Nếu `commit` không kiểm tra cờ hỏng trước khi append, client nhận lỗi nhưng sau khi khởi động lại thì giao dịch lại xuất hiện. Vì sao?
