# 05 — B+tree

[← 04 Giao dịch](04-transactions-and-snapshots.md) · [Mục lục](../README.md) · Tiếp: [06 — Kiểm thử](06-testing.md)

## 1. Vì sao B+tree

Database cần ba thao tác nhanh trên dữ liệu lớn hơn RAM: tìm theo khóa, chèn/xóa, và **quét theo khoảng có thứ tự** (`WHERE created_at BETWEEN …`, `ORDER BY`). B+tree làm cả ba trong O(log_F N) lần đọc trang, với F (fan-out) là hàng trăm, nên N = 100 triệu cũng chỉ cần 3–4 lần đọc. Mọi dữ liệu nằm ở lá, các lá nối thành chuỗi nên quét khoảng chỉ là đi dọc chuỗi.

Hash index tìm nhanh hơn nhưng không quét khoảng được. LSM-tree (RocksDB, Cassandra) ghi nhanh hơn nhưng đọc và quét tốn hơn, và cần compaction. Sổ cái đọc nhiều, cần quét theo thời gian và cần dữ liệu đúng ngay, nên B+tree hợp.

## 2. Định dạng node (slotted page)

```
 0               16                                              8192
 ┌──────────────┬──────────────┬───────── trống ─────────┬───────────────┐
 │ header 16 B  │ slot[0..n]   │                          │ cell ... cell │
 └──────────────┴──────────────┴──────────────────────────┴───────────────┘
                 mỗi slot = offset (u16) của một cell, theo thứ tự key
 lá:    cell = [độ dài key u16][độ dài value u16][key][value]
 trong: cell = [độ dài key u16][con u32][key]        con ở header = con phải cùng
```

**Vì sao có mảng slot:** cell có độ dài khác nhau. Mảng slot cố định 2 byte mỗi phần tử cho phép tìm nhị phân theo chỉ số, còn cell nằm ở đâu cũng được. PostgreSQL ("line pointer"), InnoDB và SQLite đều dùng ý tưởng này.

**Node trong có n key và n+1 con:** con ở cell i chứa các key `< key_i`; con phải cùng (lưu trong header) chứa key `≥ key cuối`. Hàm định tuyến:

```rust
fn child_index(keys, key) = số lượng key_i ≤ key   // partition_point
```

Key bằng đúng separator thì đi sang phải, khớp với việc separator là key đầu tiên của node bên phải sau khi split.

## 3. Tìm kiếm

```
pid = root
loop:
  v = View::new(trang pid)          // không cấp phát: chỉ là con trỏ vào 8 KiB
  trong → pid = v.child_for(key)    // tìm nhị phân trực tiếp trên mảng slot
  lá    → v.search(key) → sao chép đúng 1 value ra ngoài
```

**Vì sao `View` (zero-copy).** Bản đầu giải mã cả node thành `Vec<(Vec<u8>, Vec<u8>)>` cho mỗi lần đọc: một lá ~200 dòng nghĩa là ~400 lần cấp phát để lấy 1 dòng. Đo bằng `cargo run --release --example bench_session` (Windows, 2026-12-02):

| Thao tác | Giải mã cả node | `View` + chèn tại chỗ |
|---|---|---|
| INSERT trong một giao dịch | 165 µs/dòng | 17,6 µs/dòng |
| SELECT theo khóa chính (qua `range`) | 79 µs | 27 µs |
| Test `btree_model` | 35 s | 10 s |

Đây là ví dụ "đo trước, tối ưu sau": nghi phạm (cấp phát khi giải mã) được xác nhận bằng số, sửa đúng chỗ đó, và toàn bộ test + differential test với SQLite chạy lại xanh.

Chi phí: (chiều cao) lần đọc trang, và mỗi tầng một lần tìm nhị phân. Test `tree_stays_shallow` chèn 200.000 key và kiểm tra cây không quá 3 tầng.

## 4. Chèn và split

```
insert_rec(pid):
  lá:
    chèn hoặc thay giá trị
    vừa trang? → ghi lại, xong
    không vừa → chia đôi theo số byte (không phải số key)
               bên phải sang trang mới; separator = key đầu bên phải
               lá trái.next = lá phải; lá phải.next = next cũ
               trả (separator, trang mới) cho cha
  trong:
    i = child_index; (old, split) = insert_rec(children[i])
    có split → chèn separator vào keys[i], trang mới vào children[i+1]
    vừa trang? → xong; không → chia node trong:
        key giữa được **đẩy lên** (không ở lại node nào), trả cho cha
```

**Split ở root.** Root đầy thì nửa trái đang nằm trong trang root được chuyển sang một trang mới L; trang root trở thành node trong `[L | sep | R]`. Nhờ vậy **số trang của root không bao giờ đổi**: catalog chỉ cần lưu root của bảng một lần. PostgreSQL thì lưu root trong metapage và cập nhật khi root đổi; hai cách đều phổ biến.

**Vì sao chia theo byte.** Key và value có độ dài khác nhau. Chia đôi theo số key có thể để một nửa vẫn tràn. Với giới hạn mỗi cell ≤ `MAX_CELL` ≈ 1/4 trang, chia theo byte bảo đảm cả hai nửa đều vừa:

- tổng trước khi chia ≤ (8192 − 16) + MAX_CELL;
- mỗi nửa ≤ tổng/2 + MAX_CELL ≈ 0,875 trang < 1 trang.

Cũng vì giới hạn này mà mỗi node có ít nhất 4 cell, nên node trong luôn chia được.

## 5. Xóa

Xóa key khỏi lá rồi ghi lại. **Không gộp node.** Lá có thể rỗng nhưng vẫn nằm trong chuỗi; separator ở node cha vẫn đúng vì chúng chỉ là ranh giới định tuyến. Đây là đánh đổi có chủ đích:

- đúng đắn đơn giản: không có trường hợp mượn/gộp phức tạp;
- tốn chỗ: workload xóa nhiều để lại trang thưa. PostgreSQL cũng không gộp trang B-tree ngay khi xóa; VACUUM thu hồi trang rỗng sau.

## 6. Quét khoảng

`range(lower, upper)` đi xuống lá chứa `lower`, lọc các key nhỏ hơn `lower`, rồi trả dần từng entry; hết lá thì sang `next`; gặp key vượt `upper` thì dừng. Iterator chỉ giữ **một lá** trong bộ nhớ tại một thời điểm, nên quét bảng lớn không tốn RAM tỷ lệ với kích thước bảng.

## 7. Vì sao B+tree này không cần latch

B+tree đa luồng thông thường (PostgreSQL, InnoDB) phải dùng *latch crabbing*: giữ latch node cha cho tới khi chắc con không split, để reader không thấy cây đang chia dở. loopdb không cần, vì:

- writer chỉ có một, và sửa **bản sao riêng** của trang;
- reader đọc phiên bản đã commit, bất biến.

Cây "đang split" không bao giờ hiện ra với ai. Đây là lợi ích lớn nhất của thiết kế copy-on-write cộng snapshot.

## 8. Đánh đổi đã ghi nhận

| Lựa chọn | Lợi | Hại | Nâng cấp |
|---|---|---|---|
| Đọc qua `View`; chèn key mới vào lá còn chỗ thì làm tại chỗ (ghi cell, dời mảng slot bằng `copy_within`) | Nhanh, không cấp phát | Hai đường code cho cùng một node | — |
| Split, ghi đè, xóa vẫn giải mã cả node rồi mã hóa lại | Code ngắn; mã hóa lại cũng là nén cell area (không có lỗ) | Tốn CPU ở các thao tác này | Xóa slot tại chỗ + nén lười khi hết chỗ liền mạch |
| Không gộp node | Ít trường hợp biên | Lãng phí chỗ khi xóa nhiều | Gộp khi < 1/4 đầy |
| Cell ≤ ~2 KiB | Split luôn vừa | Không lưu được value lớn | Trang tràn (overflow) |
| Không nén tiền tố key | Đơn giản | Key dài tốn chỗ ở node trong | Suffix truncation (PostgreSQL 12+ làm) |

## 9. Kiểm chứng

- `random_operations_match_btreemap`: 6 seed × 25 vòng × 250 thao tác ngẫu nhiên (chèn, ghi đè, xóa, đọc, quét khoảng), value thỉnh thoảng gần 2 KiB để ép split nhiều tầng; cache chỉ 16 trang và checkpoint mỗi 64 frame để ép eviction và reset WAL; đóng/mở DB mỗi vòng; 20% số vòng rollback. Kết quả luôn phải khớp `std::collections::BTreeMap`.
- `tree_stays_shallow`, `oversized_entry_is_rejected`.

## 10. Câu hỏi tự kiểm tra

1. Vì sao separator của split ở lá là key đầu của nửa phải, còn ở node trong thì key giữa bị đẩy lên mà không ở lại?
2. Chứng minh rằng nếu mọi cell ≤ 1/4 trang thì sau khi chia theo byte, hai nửa đều vừa trang.
3. Vì sao giữ số trang root cố định giúp catalog đơn giản hơn?
4. Thiết kế này có cần latch không nếu cho phép hai writer song song? Cần thêm gì?
