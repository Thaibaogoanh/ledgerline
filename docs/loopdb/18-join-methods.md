# loopdb 18: Hash join và merge join

[Mục lục tài liệu](../README.md) · [loopdb 17: cost model](17-cost-model.md) · [loopdb 16: thống kê](16-statistics.md) · [loopdb 07: tầng SQL](07-sql-layer.md)

Code: [exec.rs](../../loopdb/src/sql/exec.rs) (`join_level`, `candidates`, `HashTable`, `MergeState`), [plan.rs](../../loopdb/src/sql/plan.rs) (`JoinMethod`, `equi_keys`, `local_conds`, `join_candidates`, `merges_valid`, bước 9 của `plan_select`), [cost.rs](../../loopdb/src/sql/cost.rs) (`HASH_BUILD`, `HASH_PROBE`, `MERGE_STEP`, `MATCH_ROW`), [explain.rs](../../loopdb/src/sql/explain.rs), công cụ đo [join_calibrate.rs](../../loopdb/examples/join_calibrate.rs), test [joins.rs](../../loopdb/tests/joins.rs) và [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M3 của hướng query engine. [M2](17-cost-model.md) cho planner một cost model, nhưng chỉ có một cách join để chọn. Bài này thêm hai cách nữa.

## 0. Vì sao cần

Trước M3, mọi join là nested loop: với mỗi dòng của bảng ngoài, đọc bảng trong một lần.
- Có index trên khóa join của bảng trong: mỗi dòng ngoài là một lần tra index. Rất tốt khi bảng ngoài ít dòng (`WHERE c.id = 42`).
- Không có index: mỗi dòng ngoài quét **cả** bảng trong. 10.000 × 100.000 dòng là 10⁹ lần đọc dòng.

Đo trên Linux, `big` 200.000 dòng join `small` 20.000 dòng theo khóa, mỗi cách bị ép bằng `SET` (§8). Bảng đầy đủ ở §5.

| dòng phía ngoài | nested loop qua index | hash join | merge join |
|---|---|---|---|
| 10 | 0,05 ms | 7,56 ms | 6,63 ms |
| 200.000 | 179,76 ms | 61,98 ms | 53,17 ms |

Không cách nào thắng ở mọi cỡ. Ít dòng ngoài: nested loop thắng hơn 100 lần, vì hash và merge phải đọc hết bảng trong trước. Nhiều dòng: hash và merge thắng khoảng 3 lần. Và đó là khi nested loop **có** index; không có index thì nested loop chạy không xong. Cost model của M2 là thứ chọn giữa chúng.

## 1. Ba cách join

| | Làm gì | Chi phí | Cần gì |
|---|---|---|---|
| **Nested loop** | mỗi dòng ngoài: đọc bảng trong qua đường truy cập của nó (có thể dùng cột ngoài làm khóa index) | `T_ngoài + rows_ngoài × T_trong` | không cần gì; nhanh khi có index |
| **Hash join** | đọc bảng trong **một lần** vào bảng băm theo khóa join; mỗi dòng ngoài: băm khóa, tra | `T_ngoài + T_trong + n_trong × BUILD + rows_ngoài × PROBE` | điều kiện bằng `a.x = b.y` |
| **Merge join** | bảng ngoài đến theo thứ tự khóa; bảng trong đọc một lần, sắp theo khóa; đi một lượt qua cả hai | `T_ngoài + T_trong (+ sort) + (n_trong + rows_ngoài) × STEP` | điều kiện bằng; bảng ngoài đã có thứ tự theo khóa |

Hash và merge đều có **chi phí khởi động** lớn: bảng trong phải được đọc hết (và băm, hoặc sắp) trước khi dòng đầu tiên ra. Nested loop có chi phí khởi động nhỏ. Đó là lý do `LIMIT` nhỏ thích nested loop ([loopdb 17 §5](17-cost-model.md)).

## 2. Một nguyên tắc cho cả ba: khóa chỉ chọn ứng viên

Executor của loopdb là đệ quy ([loopdb 07](07-sql-layer.md)): `join_level(k)` nhận một dòng của các bảng 0..k-1, tìm các dòng của bảng k, rồi gọi `join_level(k+1)`. M3 giữ nguyên khung đó. Chỉ một chỗ đổi: **các dòng ứng viên của bảng k lấy từ đâu**.
- Nested loop: đọc bảng qua đường truy cập, như trước.
- Hash: lấy nhóm dòng cùng hash với khóa của dòng ngoài.
- Merge: lấy nhóm dòng cùng khóa ở vị trí con trỏ hiện tại.

Sau đó, **mọi** ứng viên đi qua đúng một đoạn code, giống hệt nested loop: kiểm toàn bộ điều kiện `ON` (đặt `matched`), rồi điều kiện `WHERE`, rồi đi tiếp. LEFT JOIN không có dòng nào khớp thì sinh một dòng NULL, cùng một chỗ cho cả ba cách.

Hệ quả: hash và merge **không thể** trả dòng sai vì thừa ứng viên. Chúng chỉ có thể sai nếu **thiếu** ứng viên, tức bỏ sót một dòng mà SQL `=` coi là khớp. Thiết kế phải chặn đúng một điều đó:
- **Cùng kiểu mới làm khóa** (`equi_keys`). Với hai giá trị cùng kiểu (Int, Text, Bool), `Value` bằng nhau đúng khi SQL `=` đúng. `b.n = a.t` (số với chuỗi) vẫn là điều kiện join, nhưng không làm khóa băm: không có hàm băm nào đảm bảo `1` và `'1'` cùng hash.
- **NULL không khớp gì.** Dòng có khóa NULL được bỏ ngay ở cả hai phía. Bỏ nhầm thì kiểm lại cũng không cứu được, nhưng `NULL = x` không bao giờ đúng, nên bỏ là đúng.

Mutation testing xác nhận ranh giới này (§11): các mutant làm **thừa** ứng viên (không sắp theo hash, không bỏ NULL, không lọc khi đọc) đều tương đương, kết quả không đổi. Các mutant làm **thiếu** ứng viên đều bị test bắt.

## 3. Hash join

### 3.1 Dựng một lần, lúc cần

Trạng thái của từng tầng join (`LevelState`) sống suốt một lần chạy câu lệnh. Bảng băm được dựng ở **dòng ngoài đầu tiên**, không phải lúc bắt đầu. Bảng ngoài không có dòng nào thì bảng trong không bị đọc. `split_first_mut` cho tầng k giữ bảng băm của nó (mượn chỉ đọc) trong khi các tầng sau dựng bảng của chúng (mượn ghi): hai vùng nhớ tách nhau, borrow checker chấp nhận.

### 3.2 Khi đọc bảng trong một lần, lọc được gì

Đọc một lần thì đường truy cập không được dùng cột của bảng ngoài, chỉ dùng hằng số. `local_conds` gom các điều kiện **chỉ** nhắc đến bảng trong:
- điều kiện `ON` chỉ trên bảng trong: luôn được;
- điều kiện `WHERE` chỉ trên bảng trong: **chỉ với INNER JOIN**.

Vì sao LEFT JOIN không được: `a LEFT JOIN b ON b.k = a.k WHERE b.h > 2`. Một dòng `b` khớp khóa nhưng có `h = 1` vẫn là **một lần khớp**: nó làm dòng `a` không bị sinh dòng NULL, rồi bị `WHERE` loại. Nếu bỏ dòng `b` đó lúc dựng, dòng `a` thành "không khớp", sinh dòng NULL. `b.h` của dòng NULL là NULL, `NULL > 2` không đúng, nên dòng NULL cũng bị loại... trong ví dụ này. Đổi `WHERE` thành `WHERE b.h IS NULL OR b.h > 2` thì dòng NULL **lọt qua**: sai. Test có đúng câu này. Mutant "áp WHERE của LEFT JOIN khi dựng" bị nó bắt.

### 3.3 Bảng băm chỉ giữ hash

Bản đầu tiên dùng `HashMap<Vec<Value>, Vec<Vec<Value>>>`: mỗi dòng trong cấp phát một `Vec` khóa, mỗi khóa một `Vec` nhóm. Đo (§5): dựng 50.000 dòng tốn 4,7 đơn vị một dòng, 200.000 dòng tốn 6,9. Dựng còn đắt hơn đọc dòng đó từ B+tree (1 đơn vị).

Bản hiện tại (`HashTable`):
- Chỉ lưu **hash 64 bit** của khóa, không lưu khóa. Đụng hash chỉ thêm ứng viên, và §2 nói ứng viên thừa bị loại khi kiểm điều kiện. Không cần cấp phát khóa.
- Mọi dòng nằm trong **một** vector, sắp theo hash. `groups` ánh xạ hash → `(start, end)`: mỗi hash khác nhau một entry, không có `Vec` nhóm.
- Hàm băm là `RandomState`, hạt giống ngẫu nhiên **mỗi câu lệnh**. Với hạt giống cố định, ai biết hạt giống có thể chèn dữ liệu mà mọi khóa cùng một hash. Khi đó mọi dòng nằm trong một nhóm, mỗi lần tra là quét cả bảng: hash join thành nested loop không index (HashDoS). Rust chọn `RandomState` làm mặc định cho `HashMap` vì đúng lý do này.

Kết quả: 4,7 → 1,2 đơn vị một dòng ở 50.000 dòng, 6,9 → 3,1 ở 200.000. Vẫn tăng theo cỡ bảng: nhiều dòng hơn nghĩa là di chuyển và sắp nhiều bộ nhớ hơn, cache CPU chứa ít hơn. Cost model dùng `HASH_BUILD = 2,0`, giữa hai số.

### 3.4 Phía nào được băm

Luôn là bảng **sau** trong thứ tự join. PostgreSQL băm bảng nhỏ hơn. Lúc viết bài này loopdb chưa đổi được thứ tự join; từ M4 planner chọn thứ tự, nên chọn được cả phía băm ([loopdb 19](19-join-order.md) §7). EXPLAIN ở §7 cho thấy cái giá: `customers JOIN orders` băm 100.000 đơn hàng để tra bằng 10.000 khách hàng, thay vì ngược lại.

## 4. Merge join

### 4.1 Thứ tự của bảng ngoài đến từ đâu

Merge join cần các dòng ngoài đến theo thứ tự tăng của khóa. Quan sát: trong executor đệ quy, các dòng đến tầng k **theo đúng thứ tự bảng 0 sinh ra chúng**. Không cách join nào đảo thứ tự phía ngoài: nested loop, hash, merge đều xử lý từng dòng ngoài theo thứ tự đến. Vậy chỉ cần **bảng 0 được đọc theo thứ tự của khóa**.
- Full scan đọc theo khóa chính.
- Range trên index đọc theo cột của index, rồi khóa chính.
- Cột bị cố định bởi `=` thì "có thứ tự" theo nghĩa hiển nhiên.

`scan_order` trả về thứ tự đó. Nó cũng là thứ `order_satisfied` của M2 dùng để bỏ bước sort. `merges_valid` kiểm mọi merge join của plan.

Vì vậy merge join chỉ dùng khóa từ **bảng đầu tiên**. Khóa từ bảng 1 cho merge ở tầng 2 cần thứ tự của bảng 1 *trong từng nhóm của bảng 0*, không có sẵn.

### 4.2 "Thứ tự đáng quan tâm"

Bảng 0 thường rẻ nhất khi full scan. Nếu khóa merge là `o.k` có index `o_k`, đọc `o` qua `o_k` cho đúng thứ tự, nhưng mỗi dòng phải tra lại khóa chính: đắt hơn. Chỉ đáng khi merge join phía sau tiết kiệm được nhiều hơn. Trước M3, planner chỉ đưa "quét cả index theo thứ tự" làm ứng viên cho `ORDER BY` một bảng. Giờ còn đưa khi một bảng sau join với cột của bảng 0.

Đây là ý tưởng *interesting orders* của System R (Selinger và cộng sự, 1979): một thứ tự đáng giữ nếu một toán tử phía sau dùng được nó, dù tự nó đắt hơn. PostgreSQL gọi nó là *pathkeys*.

### 4.3 Bảng trong và con trỏ

Bảng trong được đọc một lần, bỏ khóa NULL, sắp ổn định theo khóa (`sort_by` của Rust chạy tuyến tính khi dữ liệu đã có thứ tự). `MergeState` giữ:
- `keys[i]`, `rows[i]`: khóa và dòng, song song (một slice không thể mượn riêng phần dòng ra khỏi các cặp `(khóa, dòng)`);
- `start..end`: nhóm có khóa bằng `last`, khóa của dòng ngoài trước.

Với mỗi dòng ngoài có khóa `v`:
1. `v` bằng `last`: trả lại đúng nhóm cũ. Đây là "mark/restore" của merge join cổ điển: nhiều dòng ngoài cùng khóa đều thấy cả nhóm.
2. `v` lớn hơn: đi tiếp từ `end` qua mọi khóa nhỏ hơn `v`, rồi lấy nhóm bằng `v`.
3. `v` **nhỏ hơn** `last`: planner đã sai về thứ tự. Executor trả lỗi `XX000`, không trả kết quả thiếu. Không câu SQL nào chạm tới nhánh này; nó ở đó để một lỗi planner sau này thành lỗi, không thành dữ liệu sai lặng lẽ.

Dòng ngoài có khóa NULL không có ứng viên và không đụng tới con trỏ. Index đặt NULL **đầu tiên**, nên nếu NULL đi vào so sánh, khóa đầu tiên khác NULL sẽ "nhỏ hơn NULL" và chạm nhánh 3. Mutant bỏ kiểm NULL bị test bắt đúng như vậy.

## 5. Chi phí: đo, sửa, đo lại

[`join_calibrate.rs`](../../loopdb/examples/join_calibrate.rs) dựng `big` (n dòng) và `small` (n/10), rồi ép hash join theo ba dạng. Ngoài phần quét hai bảng, công việc là `dựng × B + tra × P + khớp × M`. Ba dạng có (dựng, tra, khớp) khác nhau nên giải ra ba hằng số:
1. dựng `small`, tra bằng `big`: (n/10, n, n/10);
2. dựng `big`, tra bằng `small`: (n, n/10, n/10);
3. `small` với chính nó trên một cột mỗi giá trị lặp 20 lần: (n/10, n/10, 2n).

Đo trên Linux (WSL), đơn vị = một dòng full scan có `count(*)`:

| | 50.000 dòng | 200.000 dòng | Trong cost model |
|---|---|---|---|
| dựng, bản `HashMap<Vec<Value>, …>` | 4,71 | 6,90 | |
| dựng, bản chỉ giữ hash (§3.3) | 1,22 | 3,07 | `HASH_BUILD = 2,0` |
| tra | -0,01 → -0,06 | 0,12 | `HASH_PROBE = 0,2` |
| khớp (trừ `count(*)`) | 0,46–0,58 | 0,67 | `MATCH_ROW = 0,6` |
| bước merge | -0,25 → -0,10 | 0,04 | `MERGE_STEP = 0,05` |

Hệ số tra và bước merge gần 0, có lúc âm: một lần băm một số và tra bảng, hoặc một phép so sánh, nhỏ hơn độ nhiễu của phép đo (thời gian trên WSL dao động 30–50% giữa các lần chạy). Chi phí của chúng nằm ở chỗ khác: quét bảng, dựng, sắp. Cost model đặt giá trị nhỏ dương thay vì 0, để hai plan khác nhau đúng ở các bước đó không bao giờ bằng nhau tuyệt đối.

Planner so với từng cách bị ép, `big` 200.000 dòng, `WHERE b.id < N` giới hạn phía ngoài, index trên khóa phía trong cho nested loop:

| dòng phía ngoài | nested loop | hash | merge | planner chọn | thời gian của nó |
|---|---|---|---|---|---|
| 10 | 0,05 ms | 7,56 ms | 6,63 ms | Nested Loop | 0,03 ms |
| 100 | 0,10 ms | 7,10 ms | 7,18 ms | Nested Loop | 0,09 ms |
| 1.000 | 0,76 ms | 7,54 ms | 8,44 ms | Nested Loop | 0,77 ms |
| 10.000 | 8,98 ms | 11,11 ms | 8,84 ms | Hash Join | 10,54 ms |
| 200.000 | 179,76 ms | 61,98 ms | 53,17 ms | Merge Join | 63,02 ms |

Ở 10.000 dòng, ba cách cách nhau dưới 25%, trong độ nhiễu của phép đo: đó là chỗ giao nhau, và chọn cách nào cũng không sai nhiều. Ở hai đầu, planner chọn đúng cách nhanh nhất. Cột cuối khác cột của cùng cách bị ép (63 so với 53 ms ở 200.000 dòng) chỉ vì nhiễu: cùng một plan, chạy lần khác.

## 6. Planner: tìm kiếm chính xác, và một lỗi

Mỗi bảng sau bảng đầu có các ứng viên `(cách join, đường truy cập)`:
- nested loop với mỗi đường truy cập có thể dùng cột ngoài;
- nếu có khóa bằng cùng kiểu: hash với mỗi đường "đọc một lần", và merge với mỗi khóa từ bảng 0.

Bản đầu tìm kiếm theo **từng tầng một** (coordinate descent): giữ các tầng khác, đổi một tầng sang ứng viên rẻ nhất, lặp vài lượt. Test `merge_join_uses_existing_order` đỏ. Merge join với `o` đọc qua `o_k` không bao giờ được chọn, dù đó là plan rẻ nhất khi chỉ cho phép merge:
- đổi riêng tầng 0 sang `o_k`: đắt hơn (tầng 1 vẫn là hash, không cần thứ tự);
- đổi riêng tầng 1 sang merge: không hợp lệ (tầng 0 vẫn full scan, không có thứ tự theo `k`).

Cần đổi **hai** tầng cùng lúc. Mỗi bước chỉ đổi một tầng thì kẹt.

Sửa bằng một nhận xét làm cho tìm kiếm chính xác: **khi đã cố định đường đi của bảng 0, lựa chọn của các bảng sau độc lập với nhau.**
- Số dòng không phụ thuộc cách join (mọi cách kiểm cùng điều kiện).
- Chi phí tầng k chỉ phụ thuộc số dòng đến nó và lựa chọn của chính nó.
- Merge có hợp lệ hay không chỉ phụ thuộc thứ tự của bảng 0.

Vậy: với mỗi ứng viên của bảng 0, chọn rẻ nhất cho từng bảng sau, rồi giữ tổng rẻ nhất. Số lần tính chi phí là `|ứng viên bảng 0| × Σ|ứng viên bảng sau|`, không phải tích của mọi tầng. Điều này còn đúng chừng nào thứ tự join cố định. M4 đổi thứ tự join, khi đó số dòng đến mỗi tầng phụ thuộc thứ tự, và cần quy hoạch động ([loopdb 19](19-join-order.md)).

## 7. Đọc EXPLAIN

`customers` 10.000 dòng, `orders` 100.000 dòng, index `orders_customer` trên `orders(customer_id)`, đã `ANALYZE`:

```
EXPLAIN SELECT o.id, o.amount FROM customers c JOIN orders o ON o.customer_id = c.id WHERE c.id = 42;
Nested Loop  (cost=12.50..103.41 rows=10)
->  Index Scan using customers_pkey on customers c  (cond: id = 42)  (cost=5.00..6.00 rows=1)
      Filter: c.id = 42
->  Index Scan using orders_customer on orders o  (cond: customer_id = c.id)  (cost=7.50..97.41 rows=10)
      Filter: o.customer_id = c.id
```

Một khách hàng, mười đơn: nested loop qua index, 103 đơn vị.

```
EXPLAIN SELECT c.region, count(*) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.region;
HashAggregate  (group: c.region)  (cost=409876.31..409876.31 rows=20)
->  Hash Join  (cond: c.id = o.customer_id)  (cost=280000.00..369917.54 rows=99897)
      ->  Seq Scan on customers c  (cost=0.00..8000.00 rows=10000)
      ->  Hash  (cost=280000.00..280000.00 rows=100000)
            ->  Seq Scan on orders o  (cost=0.00..80000.00 rows=100000)
```

Mọi đơn của mọi khách: hash join. Chi phí khởi động của `Hash Join` (280.000) là cả bảng băm: 80.000 để đọc `orders` cộng 100.000 × `HASH_BUILD`. Bảng băm là `orders`, bảng lớn hơn (§3.4). Từ M4 ([loopdb 19](19-join-order.md)), planner có thể join `orders` trước và băm `customers`.

```
EXPLAIN SELECT c.name, o.amount FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'open';
Nested Loop  (cost=5.00..111877.96 rows=1978)
->  Seq Scan on orders o  (cost=0.00..100000.00 rows=1980)
      Filter: o.status = 'open'
->  Index Scan using customers_pkey on customers c  (cond: id = o.customer_id)  (cost=5.00..6.00 rows=1)
      Filter: c.id = o.customer_id
```

2% đơn hàng còn mở: 1.980 lần tra khóa chính (12.000 đơn vị) rẻ hơn dựng bảng băm 10.000 khách hàng (28.000 đơn vị).

Với hash và merge join:
- dòng join có `(cond: ...)`: các khóa;
- `Join Filter:` (nếu có): điều kiện kiểm trên từng ứng viên ngoài khóa và ngoài những gì đã lọc khi đọc bảng trong;
- `Hash` hoặc `Sort  (key: ...)`: bước chuẩn bị bảng trong, với chi phí khởi động bằng chi phí tổng.

## 8. `SET enable_nestloop`, `enable_hashjoin`, `enable_mergejoin`

Như PostgreSQL, và như ba công tắc của M2: tắt là cộng `DISABLED = 10¹⁰`, không cấm. Tắt cả ba thì câu lệnh vẫn chạy. SET và SHOW đọc cùng một bảng tên (`planner_flag`), nên không thể có tên chỉ SET được mà SHOW không thấy.

## 9. So với PostgreSQL

| | loopdb | PostgreSQL |
|---|---|---|
| Phía được băm | bảng sau trong `FROM` | bảng nhỏ hơn (thứ tự join do planner chọn) |
| Bảng băm lớn hơn bộ nhớ | không giới hạn, nằm hết trong RAM | `work_mem`: chia batch theo hash, ghi các batch ra file tạm (hybrid hash join) |
| Bảng băm chứa | hash 64 bit + dòng, kiểm lại mọi điều kiện | khóa + dòng, so khóa bằng hàm `=` của kiểu |
| Khóa khác kiểu | không làm khóa (vẫn là điều kiện join) | dùng được nếu có toán tử `=` hash được giữa hai kiểu (`int4 = int8`) |
| Thứ tự cho merge | từ bảng đầu; quét index theo "thứ tự đáng quan tâm" | pathkeys ở mọi tầng; thêm node Sort hay Materialize khi cần |
| Merge mark/restore | nhóm `start..end` trên dòng đã vật chất hóa | mark/restore trên chính node con, hoặc Materialize |
| Chi phí | 4 hằng số đo trên máy này | `cpu_tuple_cost`, `cpu_operator_cost`, ước lượng số batch, số lần đụng hash, ... |

## 10. Giới hạn (cố ý)

- **Không giới hạn bộ nhớ.** Hash và merge giữ cả bảng trong (sau lọc) trong RAM. Một join trên bảng 10 GB sẽ dùng hơn 10 GB. Cần `work_mem` và chia batch (bài tập 1).
- **Phía được băm cố định** theo thứ tự viết. Đã gỡ ở M4 ([loopdb 19](19-join-order.md)): planner chọn thứ tự join.
- **Merge chỉ trên một khóa**, từ bảng đầu tiên.
- **Khóa chỉ là cột**: `a.x + 1 = b.y` không làm khóa băm được.
- Thời gian đo trên WSL nhiễu 30–50%; các hằng số "tra" và "bước merge" nhỏ hơn độ nhiễu.

## 11. Kiểm chứng

- [joins.rs](../../loopdb/tests/joins.rs), 4 test:
  - **mọi cách join trả cùng dòng**: 9 câu (khóa lặp và NULL ở cả hai phía, hai khóa, khóa chuỗi với `''` và NULL, khóa cộng điều kiện cần cả hai dòng, WHERE trên bảng trong, LEFT JOIN với `ON` thêm điều kiện và `WHERE ... IS NULL OR ...`, khóa từ hai bảng ngoài khác nhau, `ORDER BY ... LIMIT`, khóa cố định bởi hằng số) × 3 cách ép. Test còn kiểm **mỗi cách đã thật sự chạy** ít nhất một lần, nếu không thì "cùng kết quả" không chứng minh gì về cách đó;
  - merge join dùng thứ tự có sẵn: qua `o_k` cho bảng ngoài, không cần sort khi join hai khóa chính;
  - planner chọn theo chi phí: vài dòng ngoài → nested loop qua index; cả bảng, khóa không index → hash; tắt hết vẫn chạy;
  - khóa khác kiểu không được băm.
- [cost_model.rs](../../loopdb/tests/cost_model.rs): test công thức của M2 thêm nested loop, `Hash`, `Hash Join`, `Sort` của merge, `Merge Join`, tất cả bị tắt; mỗi chi phí tính lại từ hằng số và so với `EXPLAIN`.
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm 5 dạng join (khóa không index và có NULL, LEFT JOIN trên khóa có NULL với `WHERE` trên bảng trong, tự join trên khóa chuỗi, ba bảng với hai khóa từ hai tầng, join có `ORDER BY ... LIMIT`). Thêm `ANALYZE` và `SET enable_*` ngẫu nhiên chỉ phía loopdb, để cùng dữ liệu đi qua mọi cách join. Script đếm cách join trong `EXPLAIN` của mỗi câu join. `--require-all-joins` (bật trong CI) làm script đỏ nếu một cách không bao giờ chạy. 20 seed: 4.531 câu khớp SQLite, gồm 1.429 nested loop, 798 hash join, 287 hash left join, 191 merge join, 92 merge left join.
- Test cũ phải sửa, và vì sao: `sql.rs::joins` kiểm "nested loop qua khóa chính", và `statistics.rs` kiểm số dòng mỗi vòng của phía trong nested loop. Không có `ANALYZE` (hoặc với bảng đủ lớn), merge hoặc hash giờ rẻ hơn. Hai test ép nested loop bằng `SET`, và `statistics.rs` thêm kiểm số dòng sau join không đổi theo cách join.
- Mutation testing: 28 mutant trên `exec.rs`, `plan.rs`, `cost.rs`, `session.rs`, `explain.rs`, mỗi mutant chạy `joins`, `cost_model`, `statistics`, `sql` và 5 seed của `sqlite_diff.py`. Kết quả **27/28** ở lần đầu. Mutant sống: "cột cố định bởi `=` không tính là có thứ tự", tức merge join trên `WHERE o.k = 5` không còn được chọn. Kết quả không đổi, chỉ plan đổi, nên không test kết quả nào thấy. Thêm một kiểm tra plan vào `merge_join_uses_existing_order`: **28/28**. Danh sách mutant cố ý không có các mutant chỉ làm **thừa** ứng viên (bỏ sắp theo hash, bỏ kiểm NULL, bỏ lọc khi đọc): theo §2 chúng tương đương, kết quả không thể đổi.

## Câu hỏi tự kiểm tra

1. Vì sao hash join và merge join có chi phí khởi động lớn, còn nested loop thì không? Điều đó ảnh hưởng thế nào tới `... LIMIT 10`?
2. Bảng băm chỉ giữ hash 64 bit, không giữ khóa. Vì sao vẫn không bao giờ trả dòng sai? Điều gì sẽ sai nếu bỏ bước kiểm lại điều kiện ở mỗi ứng viên?
3. Vì sao `RandomState` (hạt giống ngẫu nhiên mỗi câu lệnh) chứ không phải một hàm băm cố định? Mô tả cách tấn công nếu hạt giống cố định.
4. Với `a LEFT JOIN b ON b.k = a.k WHERE b.h IS NULL OR b.h > 2`, vì sao không được bỏ các dòng `b` có `h <= 2` lúc dựng bảng băm? Với INNER JOIN thì vì sao được?
5. Merge join cần dòng ngoài đến theo thứ tự khóa. Vì sao chỉ cần bảng đầu tiên được đọc theo thứ tự, dù giữa nó và merge join có thể có một hash join?
6. Coordinate descent (đổi từng tầng một) bỏ lỡ plan nào, và vì sao? Vì sao "cố định bảng 0, chọn từng bảng sau độc lập" lại chính xác? Khi nào điều đó không còn đúng?
7. Hệ số "tra" của hash join đo ra -0,06 đến 0,12. Vì sao đo không ra một số dương rõ ràng, và vì sao cost model vẫn đặt 0,2 chứ không phải 0?

## Bài tập

1. **Hybrid hash join.** Thêm giới hạn `work_mem` (số dòng). Khi bảng trong vượt giới hạn: chia cả hai phía thành 2ᵏ batch theo vài bit của hash, giữ batch 0 trong RAM, ghi các batch khác ra file tạm (một B+tree tạm, hoặc file thường), rồi join từng cặp batch. Thêm chi phí ghi/đọc batch vào cost model và kiểm planner chọn merge join khi bảng băm không vừa.
2. **Băm phía nhỏ hơn.** Không đổi thứ tự join (đó là M4), vẫn có thể băm phía **ngoài** khi nó nhỏ hơn rồi duyệt bảng trong ("hash join đảo vai"). Cần gì để vẫn giữ đúng ngữ nghĩa LEFT JOIN?
3. **Khóa biểu thức.** Cho `a.x + 1 = b.y` làm khóa băm: tính biểu thức phía ngoài cho mỗi dòng ngoài. Kiểu của biểu thức phải bằng kiểu cột phía trong. Cần sửa `equi_keys` thế nào?
4. **Merge nhiều khóa.** `ON b.k = a.k AND b.h = a.g` với bảng ngoài có thứ tự `(k, g)` (index hai cột). Mở rộng `MergeState` và `scan_ordered_by` cho một danh sách khóa.
5. **Hạt giống và tính lặp lại.** Bảng băm sắp các dòng theo hash, mà hash đổi theo hạt giống của mỗi câu lệnh. Bản đầu dùng `sort_unstable_by_key`, giờ là `sort_by_key` (ổn định). Vì sao thứ tự dòng ra của hash join có thể đổi giữa hai lần chạy với sắp không ổn định, và vì sao sắp ổn định làm nó cố định (thứ tự dòng ngoài, rồi thứ tự quét bảng trong)? Viết một test chạy cùng câu join nhiều lần, không có `ORDER BY`, và so thứ tự.
