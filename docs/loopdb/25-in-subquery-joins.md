# loopdb 25: `IN` trên subquery phức tạp thành join (Q18)

[Mục lục tài liệu](../README.md) · [loopdb 24: subquery tổng quát](24-subqueries.md) · [loopdb 21: semi-join và anti-join](21-subqueries.md) · [loopdb 20: viết lại truy vấn](20-rewrites.md)

Code:
- [plan.rs](../../loopdb/src/sql/plan.rs): `plan_query` bước 1b (`in_links`, nguồn `ANY_subquery`), `Derived.unique`, `unique_outputs`;
- [rewrite.rs](../../loopdb/src/sql/rewrite.rs): `unique_on` đọc `Derived.unique`;
- [cost.rs](../../loopdb/src/sql/cost.rs): ước lượng `HAVING` (`and_parts`);
- test [subqueries.rs](../../loopdb/tests/subqueries.rs) (`in_over_complex_subqueries_is_a_join`, `having_is_estimated`), [tpch.rs](../../loopdb/tests/tpch.rs) (kế hoạch Q18), [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M9, bài tập 6 của loopdb 24. Ở M8, Q18 là câu TPC-H chậm nhất so với SQLite (5,7×). Nguyên nhân: `o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING sum(l_quantity) > 250)` có GROUP BY, nên không làm phẳng được theo luật của M5b. Nó thành một SubPlan `IN`: một tập hash, tính một lần, rồi dùng như một bộ lọc trên `orders`. Bộ lọc thì không đổi được thứ tự join. Planner không biết tập đó nhỏ (khoảng 700 đơn ở SF 0.1), nên vẫn merge join `orders` với toàn bộ `lineitem`.

M9 biến `IN` đó thành một **join với subquery trong FROM**, như PostgreSQL. Khi đó join order (M4) thấy nó như mọi nguồn khác và có thể bắt đầu từ nó.

## 0. Cái gì đổi

```sql
-- Trước (M8): một SubPlan làm bộ lọc.
SELECT ... FROM customer, orders, lineitem
WHERE o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING sum(l_quantity) > 250)
  AND c_custkey = o_custkey AND o_orderkey = l_orderkey ...

-- Sau (M9): planner coi nó như câu này.
SELECT ... FROM customer, orders, lineitem,
     (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING ...) AS ANY_subquery
WHERE orders.o_orderkey = ANY_subquery.l_orderkey  -- semi join, thành inner join
  AND c_custkey = o_custkey AND o_orderkey = l_orderkey ...
```

Kế hoạch Q18 ở SF 0.1 (`cargo run --release --example tpch -- explain 0.1 Q18`):

```
Limit
->  Sort  (key: orders.o_totalprice DESC, orders.o_orderdate, orders.o_orderkey)
      ->  HashAggregate  (group: customer.c_name, ...)
            ->  Nested Loop
                  ->  Hash Join  (cond: orders.o_custkey = customer.c_custkey)  (rows=41505)
                        ->  Hash Join  (cond: orders.o_orderkey = ANY_subquery.l_orderkey)
                              ->  Seq Scan on orders
                              ->  Hash
                                    ->  Subquery Scan on ANY_subquery (SubPlan 1)  (rows=41505)
                        ->  Hash
                              ->  Seq Scan on customer
                  ->  Index Scan using lineitem_pkey on lineitem  (cond: l_orderkey = orders.o_orderkey)
SubPlan 1 (FROM ANY_subquery)
  HashAggregate  (group: lineitem.l_orderkey)
  ->  Seq Scan on lineitem
```

`lineitem` chỉ được quét hết một lần (để dựng tập). Lần thứ hai là tra index theo từng đơn còn lại. Ở M8, đó là một merge join đọc cả 600.050 dòng.

## 1. Khi nào được đổi

Điều kiện, trong bước 1b của `plan_query`:
1. `x IN (SELECT e ...)` là một vế AND ở cấp cao nhất của `WHERE`, và câu ngoài có `FROM`. Đây là điều kiện của M5b: trong OR hay trong CASE, một join sẽ đổi số dòng.
2. Không phải `NOT IN`. `NOT IN` thành anti join thì sai khi có NULL (loopdb 21 §3), nên vẫn là SubPlan.
3. Subquery có đúng một cột.
4. Subquery **không đọc câu ngoài ngay trên nó**. Nó được đọc các mức xa hơn (xem §2.2).
5. Không làm phẳng được theo M5b. Nếu được (một bảng, không GROUP BY), semi join của M5b tốt hơn vì nó đọc thẳng bảng và dùng được index.

Thế thì mọi `IN` còn lại thành join: trên GROUP BY, HAVING, join, LIMIT, subquery trong FROM, tên WITH. Chỉ khác ở loại join: semi hay inner (§3).

## 2. Cách làm

### 2.1. Một nguồn derived có điều kiện join

M8 đã có nguồn là subquery: `Source.derived`, quét bằng `scan_raw` qua `Runner` (loopdb 24 §4.1). M9 dùng lại nguồn đó. Với mỗi `IN` được chọn:
- lập kế hoạch subquery như một subquery trong FROM, với alias `ANY_subquery` (tên PostgreSQL dùng cho đúng trường hợp này);
- thêm một nguồn kiểu `Semi` vào sau các bảng của FROM, với điều kiện `ON ANY_subquery.col = x`;
- kiểm kiểu của `x` và cột (`42804` nếu khác, như ở SubPlan). Tham số `$n` ở `x` nhận kiểu của cột.

Semi join chỉ giữ dòng ngoài có ít nhất một dòng khớp, và không lặp dòng ngoài. Đó đúng là nghĩa của `IN` khi kết quả là TRUE. `IN` cho NULL hay FALSE thì dòng bị loại, và semi join cũng loại nó: `=` với NULL không khớp. Trong WHERE, NULL và FALSE có cùng tác dụng, nên phép đổi là đúng.

### 2.2. Tương quan: lập kế hoạch một lần, xem nó đọc gì

Subquery đọc câu ngoài (`HAVING count(*) >= p.nn - 3`) thì không thành nguồn được: nguồn trong FROM không thấy các nguồn khác cùng FROM (không có LATERAL). Vậy phải biết subquery có tương quan không, **trước** khi quyết định.

Cách làm: lập kế hoạch subquery với phạm vi tên giống SubPlan, tức câu hiện tại ở mức 1, các câu bao ngoài ở mức 2, 3, .... `Binder` ghi lại mọi tên ngoài được dùng (`captures`, loopdb 24 §3.2):
- có capture ở mức 1: subquery đọc câu này. Trả lại `params` (kiểu của `$n` mà lần lập kế hoạch này có thể đã suy ra) và giữ vế đó trong WHERE, để thành SubPlan như ở M8;
- không có: mọi capture đều ở mức 2 trở lên. Nguồn trong FROM nhìn ra ngoài từ mức của câu hiện tại, nên mỗi capture lùi một mức (`c.0 -= 1`) và thành `args` của nguồn, như subquery FROM ở M8.

Trường hợp thứ hai có trong test:

```sql
SELECT id FROM p WHERE EXISTS (
  SELECT 1 FROM q WHERE q.nn <= p.nn
    AND q.y IN (SELECT y FROM q AS q3 GROUP BY y HAVING count(*) + 1 >= p.nn)
  LIMIT 5)
```

`IN` trong cùng đọc `p.nn`. `p` không phải câu ngay trên nó (câu đó là `q`), mà là câu trên nữa. Với `q`, subquery là một nguồn có tham số `p.nn`, chạy lại mỗi khi `p.nn` đổi (và được nhớ theo giá trị, như mọi subplan).

Bỏ phép lùi mức (một mutant, §5) thì `p.nn` được đọc ở sai mức: một cột khác, hay một lỗi.

### 2.3. Vì sao vế đó không nằm lại trong WHERE

Vế `IN` bị bỏ khỏi WHERE và chỉ còn là điều kiện `ON` của semi join. Nếu giữ cả hai, subquery chạy hai lần và ước lượng số dòng tính bộ lọc hai lần.

## 3. Semi hay inner: dòng của subquery có trùng không

Semi join `orders ⋉ ANY_subquery` có một ràng buộc: `orders` phải là bên ngoài (bên được giữ). Hash semi join dựng hash từ `ANY_subquery` rồi duyệt `orders`. Nested loop semi join duyệt `orders` rồi tra subquery. Không có cách nào **bắt đầu** từ tập nhỏ rồi tra `orders`.

Nếu các giá trị `l_orderkey` của subquery không trùng nhau, thì mỗi dòng `orders` khớp nhiều nhất một dòng, và semi join bằng inner join. Inner join thì đổi chỗ được. Phép viết lại 6 (loopdb 21, `unique_on` trong rewrite.rs) đã làm phép đổi này cho bảng có khóa chính hay unique index trên các cột của điều kiện. M9 thêm một nguồn nữa cho "không trùng": tập các cột của subquery mà hai dòng của nó không cùng giá trị.

```rust
pub fn unique_outputs(p: &SelectPlan) -> Vec<Vec<usize>> {
    let Some(a) = &p.agg else { return Vec::new(); };
    if a.group_by.is_empty() { return vec![Vec::new()]; }   // một dòng
    let cols: Option<Vec<usize>> = (0..a.group_by.len())
        .map(|g| p.outputs.iter().position(|o| *o == BExpr::Col(g)))
        .collect();
    cols.into_iter().collect()
}
```

- **Có GROUP BY, mọi khóa nhóm đều có trong các cột trả về**: tập các cột đó là duy nhất. Q18: `SELECT l_orderkey ... GROUP BY l_orderkey`.
- **Có hàm gộp, không GROUP BY**: nhiều nhất một dòng. Tập rỗng là duy nhất: điều kiện join nào cũng phủ nó.
- Còn lại (join, không gộp nhóm, khóa nhóm không được trả về, ...): không biết, giữ semi join.

`unique_on` chấp nhận một nguồn derived khi có một tập trong `Derived.unique` mà mọi cột của nó đều bị buộc bằng điều kiện `=` với bên kia. Phải là **mọi** cột: `SELECT y, id ... GROUP BY y, id` với điều kiện chỉ trên `y` thì một giá trị `y` có thể có nhiều nhóm. Test có đúng trường hợp đó (với LEFT JOIN, §3.1), và một mutant "chỉ cần một cột" bị bắt ở đó.

Các ví dụ trong test `in_over_complex_subqueries_is_a_join`:

| điều kiện | kế hoạch |
|---|---|
| `x IN (SELECT y FROM q GROUP BY y)` | inner join |
| `x IN (SELECT y FROM q GROUP BY y HAVING count(*) > 1)` | inner join |
| `x IN (SELECT min(y) FROM q)` | inner join (một dòng) |
| `x IN (SELECT q.y FROM q JOIN q AS q2 ON ...)` | semi join |
| `nn IN (SELECT max(nn) FROM q GROUP BY y)` | semi join (cột trả về không phải khóa nhóm) |
| `x IN (SELECT y ... HAVING count(*) >= p.nn - 3)` | SubPlan tương quan |

### 3.1. Lợi ích phụ: bỏ LEFT JOIN thừa

Phép viết lại 5 (loopdb 20 §6) bỏ `LEFT JOIN` với một nguồn không được đọc, khi nguồn đó khớp nhiều nhất một dòng. Nó cũng hỏi `unique_on`, nên giờ nó bỏ được cả subquery gộp nhóm:

```sql
SELECT p.id FROM p LEFT JOIN (SELECT y FROM q GROUP BY y) AS d ON d.y = p.x
-- → Seq Scan on p; subquery không chạy
```

## 4. HAVING có ước lượng

Phép đổi trên chưa đủ cho Q18. Lần đo đầu: kế hoạch có `ANY_subquery`, nhưng nó được ước lượng **124.514 dòng**, bằng số nhóm. Lý do: cost model bỏ qua `HAVING`, nên coi như mọi nhóm đều qua. Với 124 nghìn đơn, tra `lineitem` theo index từng đơn đắt hơn merge join, nên planner vẫn merge join cả bảng.

Các nhóm không có thống kê cột: `sum(l_quantity)` không phải một cột có histogram. PostgreSQL ước lượng HAVING bằng các hằng số mặc định (`DEFAULT_INEQ_SEL = 1/3` cho so sánh `<`, `>`; `DEFAULT_EQ_SEL = 0,005` cho `=`). loopdb làm giống vậy: tách HAVING thành các vế AND, cho một `Estimator` không có cột nào ước lượng chúng, nên mọi vế rơi vào hằng số mặc định.

```rust
rows = groups;
if let Some(h) = &s.having {
    let none = Estimator { columns: Vec::new() };
    let mut conj = Vec::new();
    and_parts(h, &mut conj);
    rows = (rows * none.conjuncts(&conj)).max(1.0);
}
```

Q18 giờ được ước lượng 41.505 dòng (124.514 / 3). Vẫn cao gấp khoảng 60 lần số thật (khoảng 700), nhưng đủ để tra `lineitem` theo index thắng merge join. Test `having_is_estimated`: 3.000 dòng trong 300 nhóm cho `rows=300`, thêm `HAVING count(*) > 5` cho `rows=100`.

## 5. Kết quả

Đo ngày 2027-01-02, laptop Acer, WSL Ubuntu 24.04, `cargo run --release --example tpch -- bench 0.1 5` (trung vị của 5 lần, trong process) và `tests/diff/tpch_diff.py --sf 0.1 --runs 5` (qua giao thức PostgreSQL, so với SQLite 3.45.1):

| | M8 | M9 | SQLite |
|---|---|---|---|
| Q18, trong process | 758 ms | **444 ms** | |
| Q18, qua giao thức | | 480 ms | 88 ms |
| Q18, `enable_rewrites = off` (semi join, không đổi được chỗ) | | 961 ms | |

- Nhanh hơn 1,7×. Tắt rewrites thì semi join không thành inner join. Nguồn semi đứng sau mọi bảng của FROM và không đổi chỗ được (loopdb 21 §7), nên kế hoạch là `Merge Semi Join` trên kết quả của `orders ⋈ customer ⋈ lineitem` (600.050 dòng, merge join cả `lineitem`): chậm hơn cả SubPlan của M8, vì SubPlan ít ra còn lọc `orders` trước khi join. Phép đổi chỉ có lợi khi đi cùng phép viết lại 6.
- Các câu khác không đổi (trong sai số đo): Q11 48,5 ms, Q17 10,0 ms, Q22 23,3 ms. Cả 26 câu vẫn khớp SQLite ở SF 0.1.
- Vẫn chậm hơn SQLite 5,4×. Phần còn lại là dựng tập: `HashAggregate` trên 600.050 dòng `lineitem`, rồi hash join 150.000 `orders` với 41.505 dòng dự kiến. SQLite tính subquery một lần rồi tra `orders` theo khóa chính cho từng giá trị. loopdb sẽ chọn kế hoạch đó (Nested Loop từ `ANY_subquery`, Index Scan trên `orders_pkey`) nếu biết tập chỉ có 700 dòng. Ước lượng HAVING tốt hơn là việc của bài tập 2.

## 6. So với các hệ thống khác

- **PostgreSQL**: `convert_ANY_sublink_to_join` (trong `subselect.c`) làm đúng phép đổi này cho `IN`/`= ANY` không tương quan với câu ngay trên: subquery thành một range table entry tên `ANY_subquery`, nối bằng semi join. Sau đó `reduce_unique_semijoins` (`analyzejoins.c`, từ bản 11) đổi semi join thành inner join khi bên trong không trùng trên điều kiện join, dùng `query_is_distinct_for`: nó nhận GROUP BY, DISTINCT, gộp không GROUP BY (một dòng) và các phép tập hợp. Ngoài ra PostgreSQL còn có đường thứ ba: "unique-ify" bên trong (gộp nhóm trên cột join) rồi inner join, khi bên trong **có thể** trùng. loopdb chưa có đường này (bài tập 1).
- **SQLite**: với `x IN (SELECT ...)` không tương quan, SQLite tính subquery một lần vào một bảng tạm có index (ephemeral table), rồi có thể dùng nó để **tra** bảng ngoài theo index của `x` ("IN operator as an index constraint"). Vì vậy Q18 trên SQLite bắt đầu từ tập nhỏ.
- **MySQL 8**: "semijoin strategies": table pull-out, duplicate weedout, first match, loose scan, materialization. Materialization-lookup / materialization-scan tương ứng với hai hướng: tra tập từ bảng ngoài, hay quét tập rồi tra bảng ngoài.

## 7. Giới hạn

- **`NOT IN` vẫn là SubPlan.** Anti join chỉ đúng khi cả hai vế không thể NULL (loopdb 21 §3). Có thể làm phẳng khi biết cột không NULL (bài tập 3).
- **Không unique-ify.** Subquery có thể trùng (join, không GROUP BY) vẫn là semi join, nên không bắt đầu từ nó được.
- **`EXISTS` trên subquery phức tạp vẫn là SubPlan.** `EXISTS` tương quan theo định nghĩa, nên đổi nó cần khử tương quan (loopdb 24 bài tập 1).
- **Ước lượng của gộp nhóm thô**: số nhóm từ thống kê của khóa, HAVING bằng hằng số. Q18 sai 60 lần.
- **Tính duy nhất chỉ từ GROUP BY.** Chưa có `DISTINCT` (loopdb chưa có `SELECT DISTINCT`), chưa truyền tính duy nhất qua join hay qua subquery lồng (subquery trên một bảng có khóa chính, `SELECT id FROM t WHERE ...`, được biết là duy nhất chỉ khi nó được làm phẳng bằng M5b).

## 8. Kiểm chứng

- [subqueries.rs](../../loopdb/tests/subqueries.rs) `in_over_complex_subqueries_is_a_join`: 6 dạng `IN` (bảng ở §3), mỗi dạng phải cho cùng dòng với SubPlan (viết `CASE WHEN .. THEN TRUE ELSE FALSE END` để không bị đổi), có và không có `enable_hashjoin`, `enable_rewrites`; kế hoạch có và không có các mục ở bảng. Thêm: `IN` đọc câu trên hai mức (§2.2), tham số `$1` trong HAVING, lỗi `42804` và `42601`, LEFT JOIN thừa trên subquery gộp nhóm bị bỏ, LEFT JOIN trên một phần của khóa nhóm được giữ và lặp dòng.
- `having_is_estimated` (§4); `explain_shows_subplans` dùng một `IN` trong OR để vẫn thấy SubPlan `IN`.
- [tpch.rs](../../loopdb/tests/tpch.rs): kế hoạch Q18 có `Subquery Scan on ANY_subquery` và `Index Scan using lineitem_pkey`, không có `IN (SubPlan`.
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm dạng `a.x [NOT] IN (SELECT b.y FROM b JOIN b AS c ON ...)` (không unique: semi join), đếm số câu có `ANY_subquery`, CI đỏ nếu bằng 0. 20 seed: **4.560 câu khớp SQLite**, 37 câu `IN` chạy như join.
- [tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py): 26 câu khớp SQLite ở SF 0.01 (CI) và SF 0.1.
- Mutation testing: 14 mutant trên phát hiện tương quan (coi tương quan là không, không lùi mức, giữ kiểu tham số của kế hoạch bị bỏ), `unique_outputs` (một dòng không duy nhất, khóa nhóm coi là cột trả về), `unique_on` (bỏ qua `Derived.unique`, một phần của tập coi là đủ), HAVING, điều kiện join (`<>`, nhận kiểu khác nhau, luôn inner join) và kiểu của tham số ở cả ba đường `IN` (join, semi join M5b, SubPlan). Mỗi mutant chạy `subqueries`, `sql`, `tpch`, `rewrites` và 5 seed của `sqlite_diff.py`. Lần đầu: 10/12 bị bắt, 1 mutant không biên dịch được (đã viết lại), 1 sống sót. Kết quả cuối: **13/14**, mutant còn lại tương đương (§8.1).

### 8.1. Mutant sống sót tìm ra một lỗi có từ trước

Mutant "tham số của `IN` join không có kiểu" (bỏ `note_param`) sống sót. Test thêm vào để bắt nó (`describe` của `$1 IN (SELECT y FROM q GROUP BY y)` phải cho `$1` kiểu BIGINT) lại đỏ trên **code chưa bị đổi**: `42804 operator does not exist: Text = Int`.

Nguyên nhân: `expr_type` coi một tham số chưa có kiểu là text (như PostgreSQL với kiểu `unknown`). Phép kiểm kiểu của `IN` chạy **trước** `note_param`, nên `$1` luôn bị coi là text và luôn khác cột BIGINT. Lỗi này có ở cả ba đường `IN`: join của M9, semi join của M5b (`$1 IN (SELECT y FROM q)`) và SubPlan của M8. Nó có từ M5b, nhưng không test nào đặt tham số ở **vế trái** của `IN`. Sửa: gán kiểu cho tham số trước, rồi mới kiểm. Test giờ chạy `describe` và `query_with` trên cả ba đường, và hai mutant mới (gán kiểu sau khi kiểm, ở M5b và M8) bị bắt.

Mutant "giữ kiểu tham số của kế hoạch bị bỏ" (khi subquery tương quan, không trả lại `params` trước khi lập kế hoạch lại thành SubPlan) là tương đương. Lần lập kế hoạch SubPlan gán cùng các kiểu đó cho cùng các tham số. Thứ tự gán chỉ khác nhau khi hai vế của WHERE cho một `$n` hai kiểu khác nhau, mà khi đó cả hai cách đều báo lỗi. Code vẫn trả lại `params`, để một kế hoạch bị bỏ không để lại dấu vết gì.

## Câu hỏi tự kiểm tra

1. Vì sao phép đổi chỉ áp dụng cho một vế AND ở cấp cao nhất của WHERE? Viết một câu có `IN` trong OR mà đổi thành semi join cho kết quả sai.
2. `x IN (SELECT y FROM q GROUP BY y)` thành semi join. Vì sao trong WHERE, một dòng có `x` là NULL bị loại đúng như khi `IN` cho NULL? Nếu `IN` nằm trong danh sách SELECT thì sao?
3. Subquery đọc `p.nn` với `p` là câu ngay trên thì giữ SubPlan, với `p` là câu trên hai mức thì thành join. Vì sao có sự khác nhau đó? Điều gì sẽ thay đổi nếu loopdb có LATERAL?
4. `SELECT y, id FROM q GROUP BY y, id` và điều kiện join chỉ trên `y`: vì sao semi join không được đổi thành inner join? Cho một ví dụ hai dòng mà inner join trả thừa.
5. Q18 với `enable_rewrites = off` chậm hơn cả SubPlan của M8. Giải thích bằng thứ tự join mà semi join cho phép. Ước lượng HAVING 1/3 lệch 60 lần so với số thật: kế hoạch nào sẽ được chọn nếu ước lượng đúng?

## Bài tập

1. **Unique-ify.** Khi subquery có thể trùng, thêm một đường thứ ba như PostgreSQL: `HashAggregate` trên cột join của subquery rồi inner join. Cost model chọn giữa semi join (bên ngoài cố định) và unique-ify + inner join (đổi chỗ được, thêm một lần gộp).
2. **Ước lượng HAVING tốt hơn.** Với `sum(c) > k`: ước lượng phân phối của tổng theo nhóm từ thống kê của `c` (trung bình, số dòng mỗi nhóm) thay vì 1/3. So số dòng ước lượng với số thật ở Q18 cho SF 0.01, 0.1.
3. **`NOT IN` thành anti join khi không có NULL.** Nếu `x` và cột của subquery đều `NOT NULL` (ràng buộc, hay bộ lọc `IS NOT NULL` trong subquery), `NOT IN` bằng `NOT EXISTS`. Thêm phép đổi, và một test cho thấy nó **không** áp dụng khi cột có thể NULL.
4. **Tính duy nhất qua join.** Nếu `t JOIN u ON t.k = u.id` với `u.id` là khóa chính, thì mọi tập duy nhất của `t` vẫn duy nhất trong kết quả. Truyền `unique` qua join và `WHERE` trong `unique_outputs`, cho subquery FROM không gộp nhóm.
5. **Tra từ tập nhỏ.** Với kế hoạch Nested Loop từ `ANY_subquery` và Index Scan trên `orders_pkey`, đo Q18 bằng cách ép thứ tự join (hay sửa số dòng ước lượng bằng tay trong test). Lợi được bao nhiêu so với 444 ms?
