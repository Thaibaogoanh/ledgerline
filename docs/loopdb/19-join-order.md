# loopdb 19: Thứ tự join bằng quy hoạch động

[Mục lục tài liệu](../README.md) · [loopdb 18: hash join, merge join](18-join-methods.md) · [loopdb 17: cost model](17-cost-model.md) · [loopdb 16: thống kê](16-statistics.md)

Code: [join_order.rs](../../loopdb/src/sql/join_order.rs) (cả thuật toán), [exec.rs](../../loopdb/src/sql/exec.rs) (`place`, `join_level`), [cost.rs](../../loopdb/src/sql/cost.rs) (`join_step`, `estimator_at`), [plan.rs](../../loopdb/src/sql/plan.rs) (bước 7 của `plan_select`), [explain.rs](../../loopdb/src/sql/explain.rs), [session.rs](../../loopdb/src/sql/session.rs) (`join_collapse_limit`), công cụ đo [join_order_bench.rs](../../loopdb/examples/join_order_bench.rs), test [join_order.rs](../../loopdb/tests/join_order.rs) và [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M4 của hướng query engine. Đến M3, planner chọn được cách join và đường truy cập, nhưng join các bảng **đúng theo thứ tự viết** trong `FROM`. Bài này cho planner chọn cả thứ tự.

## 0. Vì sao cần

Cùng một câu hỏi viết theo hai cách:

```sql
-- (1) bảng có điều kiện chọn lọc viết cuối
SELECT count(*) FROM items i JOIN orders o ON o.id = i.order_id
                 JOIN customers c ON c.id = o.cust_id WHERE c.region = 3;
-- (2) viết từ bảng chọn lọc
SELECT count(*) FROM customers c JOIN orders o ON o.cust_id = c.id
                 JOIN items i ON i.order_id = o.id WHERE c.region = 3;
```

SQL không có thứ tự: hai câu trả cùng kết quả. Theo thứ tự viết thì (1) đọc hết 400.000 dòng `items`, join với 100.000 `orders`, rồi mới bỏ 98% vì `region`. Còn (2) bắt đầu từ 200 khách hàng của vùng 3 và đi theo index.

Đo trên Linux (WSL) bằng [join_order_bench.rs](../../loopdb/examples/join_order_bench.rs), mỗi câu chạy với `join_collapse_limit = 1` (giữ thứ tự viết) và `8` (planner chọn), trung vị 5 lần:

| câu | 20.000 orders: viết / chọn | 100.000 orders: viết / chọn | thứ tự viết → chọn |
|---|---|---|---|
| 3 bảng, điều kiện viết cuối | 37,77 / 4,43 ms (8,5×) | 227,69 / 21,17 ms (10,8×) | `i o c` → `c o i` |
| 4 bảng, hai điều kiện viết cuối | 40,50 / 4,82 ms (8,4×) | 208,53 / 14,55 ms (14,3×) | `i o c p` → `p i o c` |
| 4 bảng, tích Descartes viết đầu | 31,70 / 3,89 ms (8,2×) | 155,99 / 19,82 ms (7,9×) | `c p o i` → `p i o c` |
| 3 bảng, đã viết tốt (đối chứng) | 5,10 / 8,73 ms | 20,96 / 22,43 ms | `c o i` → `c o i` |

Dòng đối chứng chạy **cùng một plan** ở hai cột. Khác biệt 5,10 so với 8,73 ms chỉ là độ nhiễu của WSL (30–50%, như ở [loopdb 18 §5](18-join-methods.md)). Ba câu viết xấu nhanh hơn 8–14 lần, và kết quả được kiểm là giống hệt nhau.

Người viết câu lệnh không phải lúc nào cũng biết bảng nào nhỏ, điều kiện nào chọn lọc. ORM sinh SQL theo thứ tự của code chứ không theo dữ liệu. Dữ liệu cũng đổi: hôm nay `region = 3` chọn 2%, năm sau chọn 40%. Thống kê (M1) và cost model (M2) đã biết những điều đó; M4 cho chúng quyền quyết định thứ tự.

## 1. Cái gì được đổi chỗ

- **Dãy INNER JOIN ở đầu** `FROM`, tối đa 8 bảng (`MAX_DP_TABLES`, như `join_collapse_limit` mặc định của PostgreSQL).
- **LEFT JOIN và mọi thứ sau nó giữ nguyên thứ tự viết.** `a JOIN b LEFT JOIN c` thì `a`, `b` được đổi cho nhau, `c` vẫn ở sau cả hai. LEFT JOIN không giao hoán với INNER JOIN nói chung: `(a LEFT JOIN b) JOIN c` và `a LEFT JOIN (b JOIN c)` khác nhau khi điều kiện của `c` nhắc tới `b` (dòng `a` không khớp `b` có `b.* = NULL`, điều kiện trên `b` thành NULL, dòng bị bỏ ở cách đầu nhưng giữ ở cách sau).
- Bảng thứ 9 trở đi (khi tất cả là INNER) cũng giữ thứ tự viết, sau 8 bảng đầu.

`SET join_collapse_limit = N` (1..8) đổi giới hạn; `1` là giữ đúng thứ tự viết. Test và công cụ đo dùng nó để so hai thứ tự.

## 2. Dòng kết hợp giữ bố cục của `FROM`

Executor ghép các bảng thành một dòng: bảng `k` chiếm các cột `offset_k .. offset_k + số cột`. Mọi biểu thức đã bind (`BExpr::Col(i)`) trỏ vào vị trí trong dòng đó.

Đổi thứ tự join mà vẫn giữ bố cục cũ: mỗi tầng ghi vào **khoảng cột của chính bảng nó** (`place(row, src.offset, values)` trong `exec.rs`), không nối vào cuối. Dòng luôn rộng bằng cả `FROM`, các cột của bảng chưa join là `NULL`. Nhờ vậy không biểu thức nào phải viết lại: điều kiện `o.id = i.order_id` vẫn là `Col(5) = Col(1)` dù `o` được join trước hay sau `i`. Đổi thứ tự là đổi chỗ các `Source` trong vector, không đụng tới biểu thức.

Cách khác (PostgreSQL làm): mỗi node join xuất ra một "target list" riêng, và biểu thức được ánh xạ lại vào vị trí ở mỗi tầng (`set_join_references`). Cách đó tiết kiệm bộ nhớ khi bảng rộng, nhưng là một lớp code nữa có thể sai.

**Một lỗi tìm được:** test cũ `sql.rs::joins` đỏ với plan in ra `Filter: e.memo = e.account_id`, trong khi điều kiện là `e.account_id = a.id`. Chạy vẫn đúng, nhưng EXPLAIN dựng bảng tên cột bằng cách nối tên của các bảng **theo thứ tự trong plan**, tức giả định bố cục = thứ tự join. Sửa: đặt tên theo `offset`. Test của M4 chỉ đọc nhãn của các node scan nên không thấy; giờ nó kiểm thêm tên cột trong điều kiện.

## 3. Điều kiện đi đâu

Với INNER JOIN, `ON` và `WHERE` nghĩa như nhau: `a JOIN b ON x WHERE y` là `a × b` lọc bởi `x AND y`. Vậy các điều kiện của dãy bảng được đổi chỗ được gom vào **một tập chung**. Mỗi điều kiện có tập bảng nó nhắc tới (bitmask). Khi bảng `t` được join sau tập `S`, nó kiểm mọi điều kiện:
- chỉ nhắc tới các bảng trong `S ∪ {t}`, và
- có nhắc tới `t` (những điều kiện chỉ trên `S` đã được kiểm ở bước trước).

Điều kiện không nhắc tới bảng nào (`WHERE $1`, `WHERE 1 = 0`) đi vào bảng đầu tiên. Mỗi điều kiện được kiểm đúng một lần, ở bước sớm nhất có đủ cột, nên đây cũng là "đẩy điều kiện xuống" (predicate pushdown) cho mọi thứ tự.

LEFT JOIN và phần sau giữ `ON` và `WHERE` riêng như trước: với chúng hai thứ đó **khác** nghĩa (loopdb 18 §3.2).

## 4. Quy hoạch động trên tập con

### 4.1 Vì sao không thử hết

`n` bảng có `n!` thứ tự: 8 bảng là 40.320, và mỗi thứ tự còn nhân với các cách join và đường truy cập ở mỗi tầng. Nhưng phần lớn công việc lặp lại: mọi thứ tự bắt đầu bằng `{a, b}` rồi đến `c` đều có cùng tiền tố. System R (1979) chỉ ra cách dùng lại: thứ tự **tốt nhất** để join một **tập** bảng `S` không phụ thuộc vào việc sau đó join gì. Vậy chỉ cần giữ cho mỗi tập con một kết quả tốt nhất:

```
best[{t}]      = chi phí đọc t (bảng đầu)
best[S ∪ {t}]  = min over S, t ∉ S:  best[S] + chi phí join t sau S
```

`2ⁿ` tập, mỗi tập thử `n` bảng tiếp theo: với 8 bảng là 256 × 8 = 2.048 bước, không phải 40.320 thứ tự. Đây là cây **trái sâu** (left-deep): mỗi tầng join một bảng vào kết quả của các tầng trước. Executor của loopdb chỉ có dạng này.

### 4.2 Vì sao chính xác

Quy hoạch động đúng khi chi phí **cộng được theo bước**, và mỗi bước chỉ phụ thuộc vào trạng thái (ở đây là tập `S`) chứ không phụ thuộc đường đi tới nó. Với cost model của loopdb, khi bảng đầu và đường truy cập của nó đã cố định:

1. **Số dòng sau khi join tập `S` không phụ thuộc thứ tự hay cách join.** Mọi cách join kiểm cùng điều kiện (loopdb 18 §2), và mỗi điều kiện được kiểm đúng một lần, nên ước lượng của `S` là tích số dòng các bảng nhân tích độ chọn lọc của các điều kiện trong `S`. Để mọi thứ tự thấy **cùng một số**, `rows[S]` được tính một lần theo một cách phân rã cố định: `rows[S] = rows[S − hi] × rows_một_lần(hi)`, với `hi` là bảng có chỉ số cao nhất.
2. **Chi phí join `t` sau `S` chỉ phụ thuộc `S`, `t` và lựa chọn cho `t`.** `cost::join_step` trả `oc + (phần thêm)`, phần thêm chỉ phụ thuộc số dòng ngoài `rows[S]` và `t`.
3. **Merge join hợp lệ hay không chỉ phụ thuộc bảng đầu.** Thứ tự của dòng ngoài đến từ bảng đầu (loopdb 18 §4.1), nên DP chạy một lần cho mỗi cặp (bảng đầu, đường truy cập của nó), và trong mỗi lần chạy đó biết sẵn cột nào có thứ tự.
4. **Với `LIMIT`, mục tiêu vẫn tuyến tính.** LIMIT trên một join chảy (không aggregate, không sort) tính chi phí `startup + f × (total − startup)`, với `f` là tỷ lệ dòng cần đọc, cùng `f` cho mọi thứ tự (cùng số dòng ra). Vậy mục tiêu là `(1 − f) × startup + f × total`. Startup và total đều cộng theo bước, nên mục tiêu cũng cộng theo bước. Có aggregate hoặc sort thì `f = 1`.

Bỏ một trong bốn điều trên thì DP chỉ còn là heuristic. Ví dụ: nếu số dòng của `S` tính theo thứ tự (mỗi thứ tự làm tròn khác nhau), hai đường tới cùng `S` có thể có "số dòng" khác nhau. Khi đó giữ đường rẻ hơn tới `S` có thể làm bước sau đắt hơn.

### 4.3 Hòa thì theo thứ tự viết

Vòng lặp duyệt bảng đầu từ trái sang phải, các tập con theo thứ tự tăng, và chỉ thay khi **rẻ hơn hẳn**. Khi hai thứ tự bằng chi phí, thứ tự viết thắng. Người viết câu lệnh vẫn có tiếng nói khi planner không phân biệt được.

### 4.4 Tích Descartes không bị cấm

Một bước join `t` sau `S` không có điều kiện nào nối hai bên là tích Descartes. PostgreSQL tránh những bước đó nếu có thể (heuristic `have_relevant_joinclause`). loopdb để cost model quyết định: tích của 10 dòng × 40 dòng rẻ hơn nhiều so với join đúng điều kiện nhưng trên 400.000 dòng. Câu "tích Descartes viết đầu" ở §0 viết `customers JOIN products ON p.category = 7` (không điều kiện nào nối hai bảng); planner bỏ tích đó và đi `products → items → orders → customers`.

## 5. Mỗi lựa chọn chỉ tính chi phí một lần

Bản đầu tính các lựa chọn (cách join × đường truy cập) cho **mỗi** cặp `(S, t)`: 2.048 cặp với 8 bảng, mỗi cặp vài ứng viên. Lập kế hoạch cho chuỗi 8 bảng mất 8,57 ms trên Windows, lâu hơn chạy nhiều câu.

Hai nhận xét:
- Lựa chọn cho `t` chỉ phụ thuộc **các điều kiện** nó kiểm, không phụ thuộc chính tập `S`. Nhiều tập `S` cho `t` cùng tập điều kiện; với các tập không có điều kiện nào với `t` (tích Descartes) thì luôn là tập rỗng.
- Chi phí của mọi cách join **tuyến tính theo số dòng ngoài**: nested loop là `rows_ngoài × T_trong`, hash và merge là "dựng một lần + một lượng cố định mỗi dòng ngoài". Vậy mỗi lựa chọn là hai số, `fixed + per_outer × rows[S]`.

Vậy mỗi lựa chọn được tính **một lần cho mỗi (bảng, tập điều kiện)**, ở `rows = 0` và `rows = 1`, rồi dùng lại cho mọi `S`. Một `debug_assert` kiểm tính tuyến tính ở `rows = 1000`, để một thay đổi sau này của cost model (ví dụ thêm spill ra đĩa khi bảng băm lớn, vốn không tuyến tính) không làm DP sai một cách im lặng. Kết quả: 8 bảng từ 8,57 ms xuống 1,28 ms trên Windows, và 0,47–0,76 ms trên Linux:

| số bảng | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 10 |
|---|---|---|---|---|---|---|---|---|
| ms (Linux, 100.000 orders) | 0,05 | 0,09 | 0,10 | 0,13 | 0,21 | 0,30 | 0,47 | 0,56 |

Mười bảng gần bằng tám: hai bảng sau giới hạn chỉ được chọn cách join (§6), không vào DP.

## 6. Phần đuôi

Các bảng từ LEFT JOIN đầu tiên trở đi (hoặc từ bảng thứ 9) không đổi chỗ. Sau khi DP xong cho tập đầu, mỗi bảng đuôi chọn cách join và đường truy cập rẻ nhất cho nó, như M3 làm, với số dòng ngoài đã biết. Merge join ở phần đuôi cũng chỉ hợp lệ nếu bảng đầu có thứ tự theo khóa, nên phần đuôi được chọn bên trong vòng lặp theo (bảng đầu, đường truy cập), và tổng chi phí so sánh gồm cả nó.

## 7. Đọc EXPLAIN

20.000 orders, câu (1) ở §0. Theo thứ tự viết (`SET join_collapse_limit = 1`):

```
Aggregate  (cost=220272.74..220272.74 rows=1)
->  Hash Join  (cond: o.cust_id = c.id)  (cost=58080.00..219633.11 rows=1599)
      ->  Hash Join  (cond: i.order_id = o.id)  (cost=56000.00..199963.22 rows=79954)
            ->  Seq Scan on items i  (cost=0.00..64000.00 rows=80000)
            ->  Hash  (cost=56000.00..56000.00 rows=20000)
                  ->  Seq Scan on orders o  (cost=0.00..16000.00 rows=20000)
      ->  Hash  (cost=2080.00..2080.00 rows=40)
            ->  Seq Scan on customers c  (cost=0.00..2000.00 rows=40)
                  Filter: c.region = 3
```

M3 đã làm hết sức với thứ tự này: hai hash join. Nhưng tầng giữa vẫn ra 79.954 dòng, rồi 98% bị bỏ ở tầng trên.

Planner chọn (`join_collapse_limit = 8`, mặc định):

```
Aggregate  (cost=22831.36..22831.36 rows=1)
->  Nested Loop  (cost=12.50..22191.72 rows=1599)
      ->  Nested Loop  (cost=5.00..4800.00 rows=400)
            ->  Seq Scan on customers c  (cost=0.00..2000.00 rows=40)
                  Filter: c.region = 3
            ->  Index Scan using orders_cust on orders o  (cond: cust_id = c.id)  (cost=5.00..70.00 rows=10)
                  Filter: c.id = o.cust_id
      ->  Index Scan using items_order on items i  (cond: order_id = o.id)  (cost=7.50..43.48 rows=4)
            Filter: o.id = i.order_id
```

Chi phí ước lượng 22.831 so với 220.273 (gấp 9,6); đo được nhanh hơn 8,5 lần. Không tầng nào ra quá 1.600 dòng. Đọc plan: bảng ngoài cùng (dòng đầu tiên của mỗi join) là bảng được join trước.

Câu bốn bảng, với `products.category = 7` (10 sản phẩm):

```
Aggregate  (cost=15336.84..15336.84 rows=1)
->  Hash Join  (cond: o.cust_id = c.id)  (cost=2092.50..15330.44 rows=16)
      ->  Nested Loop  (cost=12.50..13074.54 rows=800)
            ->  Nested Loop  (cost=7.50..8275.00 rows=800)
                  ->  Seq Scan on products p  (cost=0.00..1000.00 rows=10)
                        Filter: p.category = 7
                  ->  Index Scan using items_product on items i  (cond: product_id = p.id)  (cost=7.50..727.50 rows=80)
                        Filter: p.id = i.product_id
            ->  Index Scan using orders_pkey on orders o  (cond: id = i.order_id)  (cost=5.00..6.00 rows=1)
                  Filter: o.id = i.order_id
      ->  Hash  (cost=2080.00..2080.00 rows=40)
            ->  Seq Scan on customers c  (cost=0.00..2000.00 rows=40)
                  Filter: c.region = 3
```

Ở đây planner bắt đầu từ `products` chứ không phải `customers`: 10 sản phẩm × 80 dòng `items` = 800, ít hơn 40 khách × 10 đơn × 4 dòng = 1.600. `customers` được join cuối bằng hash join, và bảng được băm là `customers` (40 dòng), bảng nhỏ. Ở M3 phía được băm luôn là bảng viết sau ([loopdb 18 §3.4](18-join-methods.md)); giờ thứ tự join quyết định phía nào là "sau", nên planner chọn được cả phía băm.

## 8. `SET join_collapse_limit`

Như PostgreSQL: số nguyên 1..8, mặc định 8, `SHOW join_collapse_limit` đọc lại. Giá trị ngoài khoảng là lỗi `22023`. Như các công tắc của M2 và M3, SET không bị ROLLBACK hoàn tác.

Dùng khi nào:
- **Đo và so sánh** (như ở đây): `1` cho thứ tự viết.
- **Ghim một plan** khi biết ước lượng sai và chưa sửa được thống kê: viết đúng thứ tự mong muốn rồi đặt `1`. PostgreSQL thường được dùng như vậy với các câu có nhiều bảng.

## 9. So với PostgreSQL

| | loopdb | PostgreSQL |
|---|---|---|
| Thuật toán | DP trên tập con, cây trái sâu | DP theo mức (`join_search_one_level`): trái sâu **và** bushy (`(a⋈b)⋈(c⋈d)`) |
| Nhiều bảng | 8 bảng đầu vào DP, phần còn lại theo thứ tự viết | `join_collapse_limit`/`from_collapse_limit` = 8 cho mỗi nhóm; từ `geqo_threshold` = 12 bảng dùng thuật toán di truyền (GEQO) |
| Outer join | rào chắn: LEFT JOIN và sau đó không đổi chỗ | đổi chỗ được theo các đẳng thức của outer join (`(A ⟕ B) ⟕ C = A ⟕ (B ⟕ C)` khi điều kiện của C không nhắc tới A, ...); `join_info_list` ghi ràng buộc thứ tự |
| Tích Descartes | để cost model quyết định | tránh nếu còn bước có điều kiện nối (heuristic) |
| Trạng thái của DP | một chi phí tốt nhất cho mỗi tập, mỗi lần chạy theo (bảng đầu, đường đi) | nhiều path cho mỗi tập: path rẻ nhất về total, rẻ nhất về startup, và một path cho mỗi "thứ tự đáng quan tâm" (pathkeys) |
| Ước lượng số dòng của tập | một cách phân rã cố định, cùng số cho mọi thứ tự | tính một lần cho mỗi `RelOptInfo` của tập (cùng ý) |

Hai khác biệt đáng nói nhất. **Bushy plan**: với bốn bảng `a-b` và `c-d` nối nhau bằng một điều kiện hẹp, `(a⋈b)⋈(c⋈d)` có thể rẻ hơn mọi cây trái sâu; executor của loopdb chỉ chạy được cây trái sâu (bài tập 2). **Nhiều path cho mỗi tập**: PostgreSQL giữ một path cho mỗi thứ tự dòng hữu ích. loopdb giải bài toán đó bằng cách chạy DP riêng cho mỗi đường truy cập của bảng đầu, vì thứ tự chỉ có thể đến từ bảng đầu (không cách join nào của loopdb tạo ra thứ tự mới).

## 10. Giới hạn (cố ý)

- **Chỉ cây trái sâu.** Không có bushy plan (bài tập 2).
- **LEFT JOIN là rào chắn.** `a LEFT JOIN b ... JOIN c ...` không bao giờ đưa `c` lên trước `b`, dù hợp lệ khi điều kiện của `c` không nhắc tới `b` (bài tập 3).
- **8 bảng.** Bảng thứ 9 trở đi theo thứ tự viết; không có tìm kiếm heuristic cho câu rất nhiều bảng.
- **Ước lượng sai thì thứ tự sai.** DP chính xác **theo cost model**. Sai số ước lượng nhân lên theo số tầng join (mỗi điều kiện giả định độc lập với các điều kiện khác), nên câu càng nhiều bảng thì "tối ưu" càng có thể không phải là nhanh nhất thật. Đây là giới hạn chung của mọi planner dựa trên chi phí; `join_collapse_limit = 1` là lối thoát.
- **Phía được băm vẫn là bảng join sau**, nhưng giờ planner chọn được bảng nào join sau, nên trong dãy INNER JOIN điều đó không còn là giới hạn.

## 11. Kiểm chứng

- [join_order.rs](../../loopdb/tests/join_order.rs), 10 test:
  - **thứ tự chọn là rẻ nhất**: 30 câu ngẫu nhiên 3–4 bảng (`FROM` liệt kê bằng dấu phẩy, điều kiện trong `WHERE`, một phần ba có `LIMIT`). Mỗi câu được viết lại theo **mọi hoán vị** của danh sách bảng, mỗi hoán vị lập kế hoạch với `join_collapse_limit = 1` (với thứ tự cố định đó là tìm kiếm chính xác của M3). Chi phí của plan DP chọn phải **bằng** chi phí của hoán vị rẻ nhất. Đây là kiểm chứng trực tiếp cho §4.2; cả 30 câu bằng nhau đến sai số làm tròn;
  - **bảng chọn lọc lên đầu**: câu viết `a, b, c` với điều kiện trên `c` được chạy `c, a, b`; chi phí ước lượng thấp hơn ít nhất 5 lần so với thứ tự viết; cùng kết quả; tên cột trong các điều kiện của EXPLAIN đúng (§2);
  - **không bị ép tích Descartes khi có điều kiện nối**;
  - **LEFT JOIN không đổi chỗ**: dãy INNER trước nó vẫn đổi được; có dòng NULL; LEFT JOIN viết đầu thì không bảng nào đổi chỗ;
  - **mọi thứ tự trả cùng dòng**: 40 câu ngẫu nhiên từ 3 đến 5 bảng (INNER và LEFT, khóa có NULL và lặp, điều kiện cần cả hai dòng), mỗi câu × `join_collapse_limit` 8 và 1 × ba cách join được ưu tiên = 6 lần chạy so với nhau. Test kiểm ít nhất 10 trong 40 câu thật sự được đổi thứ tự; nếu không, "cùng kết quả" không chứng minh gì;
  - **nhiều hơn 8 bảng**: chuỗi 10 bảng, 2 bảng cuối giữ thứ tự viết, kết quả đúng, lập kế hoạch dưới 2 giây trong bản debug;
  - `SET`/`SHOW join_collapse_limit` và lỗi khi ngoài khoảng;
  - **hòa thì theo thứ tự viết**: ba bản của cùng một bảng nối nhau đối xứng, viết theo hai thứ tự, mỗi lần giữ đúng thứ tự viết;
  - **LIMIT ưu tiên plan ra dòng sớm**: không LIMIT thì không phải nested loop; `LIMIT 3` thì nested loop (không phải dựng bảng băm trước);
  - **điều kiện hằng được giữ**: `WHERE 1 = 0` trên join ba bảng trả 0 dòng.
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm 3 dạng câu viết theo thứ tự xấu (bảng có điều kiện viết cuối; bốn bảng với tự join; LEFT JOIN sau dãy INNER), thêm `SET join_collapse_limit` ngẫu nhiên chỉ phía loopdb. Script so thứ tự các scan trong EXPLAIN với thứ tự viết và đếm số câu bị đổi; `--require-all-joins` (bật trong CI) giờ cũng đỏ nếu không câu nào bị đổi. 20 seed: 4.593 câu khớp SQLite, 875 câu join chạy theo thứ tự khác thứ tự viết.
- Test cũ phải sửa, và vì sao:
  - `sql.rs::joins` kiểm "nested loop qua khóa chính của `entries`". Không có ANALYZE, hai bảng được coi là 1.000 dòng mỗi bảng. Tra khóa chính `accounts` một lần mỗi dòng `entries` rẻ hơn quét một khoảng `entries` mỗi tài khoản, nên planner đổi thứ tự. Test giờ kiểm plan mới, kèm điều kiện `(cond: id = e.account_id)` với tên cột đúng.
  - `statistics.rs` kiểm số dòng mỗi vòng **của một thứ tự cho trước**, nên ghim thứ tự viết bằng `join_collapse_limit = 1`.
- Mutation testing: 17 mutant trên `join_order.rs`, `exec.rs`, `session.rs`, mỗi mutant chạy `join_order`, `joins`, `cost_model`, `statistics`, `sql` và 5 seed của `sqlite_diff.py`. Lần đầu **12/17**. Năm mutant sống, và cả năm chỉ ra một lỗ thật trong test:
  - "bỏ điều kiện hằng" (`WHERE 1 = 0` trên join không còn được kiểm): **kết quả sai**, nhưng không test hay seed nào có điều kiện hằng trong một join;
  - "số dòng của tập bỏ qua các bảng trước", "đường đầu tiên tới một tập thắng", "LIMIT bị bỏ qua": plan tệ hơn nhưng kết quả đúng, và test chỉ kiểm thứ tự ở vài câu chọn tay;
  - "hòa thì thứ tự cuối thắng": không test nào có hai thứ tự bằng chi phí.

  Thêm bốn test cuối ở trên, trong đó test "rẻ nhất" so với vét cạn: **17/17**. Bài học giống M3: một planner có thể sai theo hai cách, trả kết quả sai hoặc chọn plan tệ. Test kết quả chỉ bắt được cách thứ nhất; cách thứ hai cần một chuẩn để so (ở đây là vét cạn).

## Câu hỏi tự kiểm tra

1. Vì sao giữ bố cục dòng theo `FROM` (mỗi tầng ghi vào khoảng cột của bảng nó) làm việc đổi thứ tự join đơn giản hơn? Lỗi EXPLAIN ở §2 cho thấy giả định nào còn sót lại, và vì sao test chạy câu lệnh không bắt được nó?
2. Với INNER JOIN, vì sao gom `ON` và `WHERE` vào một tập là đúng? Cho một ví dụ cụ thể mà làm vậy với LEFT JOIN cho kết quả sai.
3. Quy hoạch động chỉ giữ **một** kết quả tốt nhất cho mỗi tập bảng. Nêu bốn điều làm cách đó chính xác với cost model của loopdb (§4.2). Nếu số dòng của tập `S` được tính theo từng thứ tự (mỗi thứ tự một số), điều gì có thể sai?
4. Vì sao DP chạy riêng cho mỗi (bảng đầu, đường truy cập của nó), thay vì một lần? PostgreSQL giải cùng vấn đề bằng cách nào?
5. Vì sao chi phí của mỗi cách join tuyến tính theo số dòng ngoài, và điều đó cho phép tối ưu gì? Một hybrid hash join (bảng băm tràn ra đĩa khi vượt `work_mem`) có còn tuyến tính không, và `debug_assert` ở §5 sẽ làm gì?
6. `a LEFT JOIN b ON b.x = a.x JOIN c ON c.y = a.y`: vì sao loopdb không đưa `c` lên trước `b`? Đổi như vậy có thực sự sai trong trường hợp này không?

## Bài tập

1. **Thứ tự tham lam để so sánh.** Viết một bản chọn thứ tự tham lam: bắt đầu từ bảng ít dòng nhất sau lọc, mỗi bước thêm bảng làm chi phí tăng ít nhất. Tìm một câu mà tham lam chọn sai còn DP chọn đúng, và đo cả hai bằng `join_order_bench`.
2. **Bushy plan.** Cho phép DP ghép hai tập con không giao nhau, `best[S₁ ∪ S₂] = best[S₁] + best[S₂] + join(S₁, S₂)`. Executor cần gì để join hai kết quả trung gian (gợi ý: hash join với phía trong là một kết quả đã vật chất hóa)? Số bước của DP tăng từ `2ⁿ × n` lên bao nhiêu?
3. **Đổi chỗ qua LEFT JOIN.** Cho phép `c` lên trước `b` trong `a LEFT JOIN b ON p(a,b) JOIN c ON q(a,c)` khi `q` không nhắc tới `b`. Viết điều kiện tổng quát (đọc "outer join identities" trong bài của Galindo-Legaria và Rosenthal, hoặc `make_outerjoininfo` trong PostgreSQL), rồi kiểm bằng `sqlite_diff.py`.
4. **Nhiều hơn 8 bảng.** Thêm một tìm kiếm cho câu từ 9 bảng trở lên: chia các bảng thành nhóm 8 theo đồ thị điều kiện và chạy DP trong mỗi nhóm, hoặc tìm kiếm cục bộ (đổi chỗ hai bảng, giữ nếu rẻ hơn). Đo thời gian lập kế hoạch và chất lượng plan so với thứ tự viết ở 12 và 16 bảng.
5. **Phát hiện ước lượng sai.** Thêm `EXPLAIN ANALYZE` (số dòng thật mỗi node) và tìm, trên dữ liệu có cột tương quan (`region` và `country` luôn đi cùng nhau), một câu mà DP chọn thứ tự chậm hơn thứ tự viết. Giải thích bằng giả định độc lập giữa các điều kiện.
