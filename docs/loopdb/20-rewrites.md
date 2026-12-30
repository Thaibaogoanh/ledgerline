# loopdb 20: Viết lại truy vấn

[Mục lục tài liệu](../README.md) · [loopdb 19: thứ tự join](19-join-order.md) · [loopdb 18: hash join, merge join](18-join-methods.md) · [loopdb 17: cost model](17-cost-model.md)

Code: [rewrite.rs](../../loopdb/src/sql/rewrite.rs) (cả năm phép viết lại), [plan.rs](../../loopdb/src/sql/plan.rs) (bước 7 của `plan_select`), [explain.rs](../../loopdb/src/sql/explain.rs) (`One-Time Filter`), [session.rs](../../loopdb/src/sql/session.rs) (`enable_rewrites`), công cụ đo [rewrite_bench.rs](../../loopdb/examples/rewrite_bench.rs), test [rewrites.rs](../../loopdb/tests/rewrites.rs) và [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M5a của hướng query engine. M2–M4 chọn **cách chạy** một câu lệnh: đường truy cập, cách join, thứ tự join. Bài này đổi **chính câu lệnh** thành một câu tương đương mà các bước đó làm tốt hơn. M5b sẽ thêm subquery (`IN (SELECT ...)`, `EXISTS`) và viết lại chúng thành join.

## 0. Vì sao cần

Cost model chỉ chọn được trong những gì nó được cho. Một `LEFT JOIN` không đổi chỗ được (loopdb 19 §1), nên M4 không làm gì được với:

```sql
SELECT count(*) FROM items i LEFT JOIN orders o ON o.id = i.order_id
                 LEFT JOIN customers c ON c.id = o.cust_id
WHERE c.region = 3;
```

Nhưng `WHERE c.region = 3` loại mọi dòng mà `c` là NULL, tức đúng những dòng LEFT JOIN thêm vào. Câu này **là** một inner join, chỉ viết bằng LEFT. ORM hay sinh dạng này (mọi quan hệ là LEFT JOIN, rồi lọc). Viết lại thành inner join thì M4 đổi được thứ tự và bắt đầu từ 40 khách hàng của vùng 3.

Đo trên Linux (WSL) bằng [rewrite_bench.rs](../../loopdb/examples/rewrite_bench.rs), mỗi câu chạy với `SET enable_rewrites = off` và `on`, trung vị 5 lần, kết quả được kiểm là giống nhau:

| câu | phép viết lại | 20.000 orders: không / có | 100.000 orders: không / có |
|---|---|---|---|
| LEFT JOIN, `WHERE` trên bảng của nó (§0) | LEFT → INNER, rồi M4 đổi thứ tự | 68,11 / 7,30 ms (9,3×) | 483,04 / 39,85 ms (12,1×) |
| hằng qua khóa join (`o.id = 4242`) | lớp tương đương | 0,09 / 0,07 ms | 0,08 / 0,08 ms |
| LEFT JOIN không dùng cột, khóa duy nhất | bỏ join | 50,10 / 26,66 ms (1,9×) | 244,07 / 113,58 ms (2,1×) |
| `o.day = 5 AND o.day = 6`, không index | lớp tương đương → bộ lọc một lần | 6,32 / 0,05 ms | 22,00 / 0,03 ms |

Hai dòng cần đọc đúng:
- **Hằng qua khóa join không nhanh hơn.** Plan cũ đã tra `orders` theo khóa chính rồi tra `items` theo `order_id = o.id`; plan mới tra `items` theo `order_id = 4242`. Cùng số lần đọc. Lợi ích của lớp tương đương nằm ở chỗ khác: khi bảng có hằng **không** phải bảng tốt nhất để bắt đầu, hoặc khi ước lượng số dòng của join đúng hơn (§5.2). Ví dụ được giữ lại để cho thấy phép viết lại không phải lúc nào cũng thắng.
- **Mâu thuẫn nhanh hơn 136–675 lần** chỉ vì câu cũ phải quét cả `orders` để thấy không dòng nào thỏa. Con số lớn không nói gì về phép viết lại, chỉ nói rằng không làm gì thì nhanh hơn làm.

## 1. Năm phép viết lại

Chạy sau khi bind (mọi tên đã thành số cột) và trước khi chọn thứ tự join, theo thứ tự này:

| | Phép | Ví dụ | Được gì |
|---|---|---|---|
| 1 | Gấp hằng số | `k = 2 * 3 + 1` → `k = 7`; `x AND TRUE` → `x` | tính một lần chứ không phải mỗi dòng; `k = 7` dùng được index (`2 * 3 + 1` cũng dùng được, nhưng phải tính ở mỗi lần quét) |
| 2 | LEFT JOIN → INNER JOIN | ví dụ ở §0 | M4 đổi được thứ tự; đường truy cập dùng được cả `WHERE` |
| 3 | Bộ lọc một lần | `WHERE 1 = 0`, `WHERE $1` | kiểm trước khi đọc bảng nào |
| 4 | Lớp tương đương | `a.x = b.y AND b.y = 5` → `a.x = 5 AND b.y = 5` | cả hai bảng dùng index trên hằng số; `x = 5 AND x = 6` → không dòng nào |
| 5 | Bỏ join thừa | `a LEFT JOIN b ON b.id = a.b_id` mà không dùng cột nào của `b` | không đọc `b` |

Thứ tự có lý do: (2) có thể biến điều kiện thành điều kiện của inner join, cho (3) và (4) thêm việc; (5) chạy cuối, trên các LEFT JOIN còn lại.

Mỗi phép giữ **đúng** kết quả. Không có phép nào "thường đúng" hay "đúng trừ khi có NULL". Phần khó của bài này là NULL.

## 2. Gấp hằng số

`fold` đi từ lá lên. Một biểu thức con không có cột và không có tham số được tính bằng chính `exec::eval`, cùng hàm executor dùng, nên không thể tính khác.

Ba điểm cần để ý:
- **Lỗi không được dời sang lúc lập kế hoạch.** `1 / 0` tính ra lỗi; khi đó biểu thức được giữ nguyên, và lỗi (nếu có dòng nào chạm tới) vẫn là lỗi lúc chạy như trước. PostgreSQL thì gấp ngay và báo lỗi lúc lập kế hoạch, kể cả khi không dòng nào cần nó. Cả hai cách đều hợp lệ theo chuẩn SQL; loopdb chọn cách không làm đổi hành vi.
- **Rút gọn AND/OR theo logic ba giá trị.** `x AND FALSE` là `FALSE` kể cả khi `x` là NULL, `x OR TRUE` là `TRUE`. `x AND TRUE` là `x`, `x OR FALSE` là `x`. Nhưng `x AND NULL` **không** rút gọn được: nó là NULL khi `x` là TRUE hoặc NULL, và FALSE khi `x` là FALSE.
- `NOT NOT x` là `x`, cũng đúng khi `x` là NULL (`NOT NULL` là NULL).

Sau khi gấp, điều kiện `TRUE` bị bỏ. Một điều kiện `FALSE` ở `WHERE` thành bộ lọc một lần (§4).

## 3. LEFT JOIN thành INNER JOIN

### 3.1 Khi nào được

`a LEFT JOIN b ON p` cho mọi dòng của `a JOIN b ON p`, cộng thêm, với mỗi dòng `a` không khớp, một dòng có mọi cột của `b` là NULL. Nếu một điều kiện `q` áp lên cả dòng đã join luôn **không đúng** (FALSE hoặc NULL) khi mọi cột của `b` là NULL, thì `q` bỏ hết các dòng thêm vào, và kết quả bằng inner join.

Điều kiện nào áp lên cả dòng: mọi điều kiện của `WHERE`, và `ON` của một **inner** join đến sau (`ON` của một LEFT JOIN đến sau thì không: nó chỉ quyết định khớp hay không, dòng vẫn ra).

### 3.2 Phân tích NULL

`nullish(e)`: `e` chắc chắn là NULL khi mọi cột của `b` là NULL.
- Cột của `b`, hằng `NULL`: có. Cột bảng khác, hằng khác, tham số: không.
- Hầu hết phép toán là "strict": một toán hạng NULL thì kết quả NULL. `+`, `=`, `<`, `||`, `LIKE`, `-x`, `CAST`, `lower`, `abs`, `x IN (...)`: `nullish` nếu một toán hạng `nullish`.
- **Không strict:** `AND` (`NULL AND FALSE` = `FALSE`), `OR` (`NULL OR TRUE` = `TRUE`): chỉ `nullish` nếu cả hai vế. `coalesce`: chỉ nếu mọi tham số. `IS NULL`: không bao giờ NULL.

`rejects_nulls(e)`: `e` không bao giờ TRUE khi `b` là NULL. Đúng nếu `nullish(e)`, hoặc:
- `l AND r`: một vế bác bỏ là đủ;
- `l OR r`: cần cả hai vế;
- `x IS NOT NULL` với `x` nullish.

Ví dụ:

| `WHERE` | Bác bỏ NULL của `c`? | Vì sao |
|---|---|---|
| `c.tag = 3` | có | `NULL = 3` là NULL |
| `c.tag + 1 = 4 AND a.k < 15` | có | vế trái bác bỏ |
| `c.tag = 3 OR c.tag = 4` | có | cả hai vế |
| `c.tag = 3 OR a.k = 1` | **không** | dòng `c` NULL với `a.k = 1` vẫn ra |
| `c.id IS NULL` | **không** | đây chính là "dòng không khớp" (anti-join viết tay) |
| `coalesce(c.tag, 3) = 3` | **không** | `coalesce(NULL, 3) = 3` là TRUE |
| `NOT (c.tag IS NOT NULL)` | **không** | là `c.tag IS NULL` |

Phân tích này **bảo thủ**: nó có thể trả "không" cho một điều kiện thật ra bác bỏ (khi đó LEFT JOIN giữ nguyên, chậm hơn nhưng đúng), nhưng không bao giờ trả "có" sai (khi đó kết quả sẽ sai). Mọi trường hợp không biết đều là "không".

### 3.3 Từ cuối lên

`a LEFT JOIN b ON b.a_id = a.id LEFT JOIN c ON c.id = a.c_id AND c.tag = b.v WHERE c.tag = 2`: `WHERE` bác bỏ NULL của `c`, nên `c` thành inner. Giờ `ON` của `c` (`c.tag = b.v`) là `ON` của một inner join đến sau `b`, và nó bác bỏ NULL của `b`, nên `b` cũng thành inner. Duyệt từ join cuối lên đầu thì một lượt là đủ.

## 4. Bộ lọc một lần

Một điều kiện không nhắc tới cột nào (`1 = 0`, `$1`, kết quả gấp ra `FALSE`) cho cùng một giá trị với mọi dòng. Trước M5 nó nằm ở bảng đầu và được kiểm lại trên **từng dòng**. Giờ nó chuyển vào `const_filter`, executor kiểm một lần trước khi đọc bảng nào. EXPLAIN in như PostgreSQL:

```
Aggregate  (cost=24006.65..24006.65 rows=1)
->  Result
      One-Time Filter: FALSE
      ->  Nested Loop  (cost=7.50..24006.53 rows=1)
            ...
```

Cây phía dưới vẫn được in, nhưng không chạy.

Chỉ lấy từ `WHERE` và `ON` của inner join. `a LEFT JOIN b ON ... AND 1 = 0` nghĩa là "không dòng `b` nào khớp", tức mọi dòng `a` ra với `b` NULL, chứ **không** phải "không dòng nào". Test kiểm đúng trường hợp đó: 400 dòng, cột của `c` đều NULL.

## 5. Lớp tương đương

### 5.1 Ý tưởng

`a.c_id = c.id AND c.id = 7`. Planner M4 thấy hai điều kiện: một hằng trên `c`, một khóa join. Nó tra `c` theo khóa chính, rồi tra `a` theo `a.c_id = c.id`, ổn. Nhưng nếu thứ tự rẻ hơn là bắt đầu từ `a`, nó không biết rằng `a.c_id` cũng phải bằng 7.

Các cột nối với nhau bằng `=` tạo thành **lớp tương đương** (union-find trên số cột). Nếu một lớp có hằng số, mọi cột trong lớp bằng hằng đó. Phép viết lại thay **mọi** đẳng thức của lớp bằng một điều kiện `cột = hằng` cho **mỗi** cột:

```
a.c_id = c.id AND c.id = 7   →   a.c_id = 7 AND c.id = 7
```

Tương đương: nếu `c.id = 7` thì `a.c_id = c.id` khi và chỉ khi `a.c_id = 7`. Và không có NULL nào lọt qua: `a.c_id = 7` loại `a.c_id` NULL, đúng như `a.c_id = c.id` làm.

### 5.2 Vì sao **thay** chứ không **thêm**

Thêm `a.c_id = 7` mà giữ `a.c_id = c.id` cũng đúng kết quả, nhưng làm hỏng ước lượng. Cost model giả định các điều kiện độc lập (loopdb 16), nên nhân độ chọn lọc của cả hai, trong khi điều kiện thứ hai không lọc thêm gì. Số dòng ước lượng nhỏ đi hàng trăm lần, rồi M4 chọn thứ tự theo con số sai. PostgreSQL làm cùng cách: một `EquivalenceClass` có hằng sinh `cột = hằng` cho mỗi thành viên và không sinh điều kiện join nào giữa chúng.

### 5.3 Điều kiện được dùng

- Chỉ đẳng thức **cùng kiểu**: hai cột cùng kiểu, hoặc cột và hằng không NULL cùng kiểu. Chỉ khi đó `Value` bằng nhau mới đúng là `=` của SQL (loopdb 18 §2).
- Chỉ điều kiện áp lên cả dòng (`WHERE`, `ON` của inner join), và chỉ trên cột của bảng inner. Đẳng thức trong `ON` của một LEFT JOIN chỉ quyết định khớp, không hạn chế dòng ra.
- Hai hằng khác nhau trong một lớp (`a.c_id = 3 AND c.id = 4` qua `a.c_id = c.id`): không dòng nào thỏa, câu lệnh thành bộ lọc một lần `FALSE`.
- Tham số (`$1`) **không** làm hằng của lớp. Không có lý do sâu xa: chỉ là chưa làm (bài tập 2). Test merge join của M3 dùng đúng điều đó để vẫn có một merge join trên cột cố định bởi `=`.

Lớp **không** có hằng (`a.x = b.y AND b.y = c.z`) để nguyên. Sinh thêm `a.x = c.z` cho M4 thêm một cách join `a` với `c` không qua tích Descartes, nhưng gặp lại vấn đề ước lượng ở §5.2: khi join `c` sau `{a, b}` thì cả `b.y = c.z` và `a.x = c.z` cùng áp. PostgreSQL giải bằng cách chọn **một** đẳng thức của lớp cho mỗi bước join, ngay trong lúc tìm thứ tự. Đó là bài tập 3.

## 6. Bỏ join thừa

`SELECT i.qty FROM items i LEFT JOIN products p ON p.id = i.product_id`. Không cột nào của `p` được dùng ngoài `ON` của nó. LEFT JOIN cho mỗi dòng `i`:
- đúng một dòng nếu có đúng một `p` khớp;
- đúng một dòng (với `p` NULL) nếu không có;
- **nhiều** dòng nếu nhiều `p` khớp.

Nếu `ON` cố định một khóa **duy nhất** của `p` (khóa chính, hoặc mọi cột của một unique index, bằng các giá trị không đến từ `p`), thì trường hợp thứ ba không xảy ra. Mỗi dòng `i` ra đúng một lần, không mang gì của `p`, nên join không làm gì, và bị bỏ (PostgreSQL: `analyzejoins.c`).

Ba điều kiện, test kiểm từng cái:
- **LEFT**, không phải inner: inner join bỏ dòng `i` không khớp.
- **Khóa duy nhất**: `ON c.tag = a.k` (không duy nhất) giữ nguyên.
- **Không dùng cột nào**: kiểm ở danh sách cột ra, `WHERE`, `ORDER BY`, `ON` của bảng khác, và với câu có `GROUP BY`, ở các cột nhóm và tham số của hàm gộp (`count(c.id)` dùng `c`; `count(*)` thì không).

Duyệt từ join cuối lên: `a LEFT JOIN a x ON x.id = a.k LEFT JOIN c ON c.id = x.c_id`. `x` chỉ được dùng trong `ON` của `c`; bỏ `c` xong thì `x` thành không dùng, và bỏ được nốt.

Bố cục dòng theo `FROM` (loopdb 19 §2) làm việc này dễ: bỏ một `Source` khỏi danh sách, các cột của nó vẫn có chỗ trong dòng (luôn NULL, không ai đọc), không biểu thức nào phải sửa.

## 7. `SET enable_rewrites`

Riêng loopdb, PostgreSQL không có công tắc này. Dùng để đo (§0) và để test: [rewrites.rs](../../loopdb/tests/rewrites.rs) chạy mỗi câu hai lần, có và không có các phép viết lại, và so kết quả. `sqlite_diff.py` bật tắt nó ngẫu nhiên.

## 8. So với PostgreSQL

| | loopdb | PostgreSQL |
|---|---|---|
| Gấp hằng số | `exec::eval`; lỗi thì giữ nguyên | `eval_const_expressions`; lỗi báo ngay lúc lập kế hoạch |
| LEFT → INNER | phân tích NULL bảo thủ (`rejects_nulls`) | `reduce_outer_joins` với `find_nonnullable_rels`; cùng ý, nhiều hàm "strict" hơn |
| Bộ lọc một lần | `const_filter`, node `Result` | `gating qual`, node `Result` |
| Lớp tương đương | chỉ lớp có hằng; thay đẳng thức bằng `cột = hằng` | mọi lớp (`EquivalenceClass`), sinh đẳng thức join khi cần ở mỗi bước, dùng cho cả thứ tự dòng (pathkeys) |
| Bỏ join | LEFT JOIN trên khóa duy nhất, không dùng cột | như vậy (`analyzejoins.c`) |
| Subquery | chưa có (M5b) | kéo subquery lên (`pull_up_subqueries`), `IN`/`EXISTS` thành semi-join và anti-join |

## 9. Giới hạn (cố ý)

- **Lớp không có hằng** để nguyên (§5.3, bài tập 3).
- **Tham số không làm hằng của lớp** (bài tập 2).
- **Phân tích NULL chỉ biết các hàm có sẵn.** Mỗi hàm mới (`nullif`, `CASE`, hàm do người dùng viết) phải được khai báo strict hay không trong `nullish`; khai báo sai theo hướng "strict" là kết quả sai (bài tập 1).
- **Không có subquery** (M5b).
- Các phép chỉ chạy trên `SELECT`; `UPDATE`/`DELETE` có `WHERE` riêng, một bảng, chưa cần.

## 10. Kiểm chứng

- [rewrites.rs](../../loopdb/tests/rewrites.rs), 6 test. Mọi câu trong đó chạy hai lần (`enable_rewrites` on/off) và so kết quả:
  - **gấp hằng số**: `k = 2 * 3 + 1 AND (TRUE OR k > 1)` thành index scan `k = 7`; `FALSE AND x` với `x` NULL; lỗi trong biểu thức con vẫn là lỗi;
  - **bộ lọc một lần**: `WHERE 1 = 0` trên join (`One-Time Filter: FALSE`), aggregate trả 0, tham số `$1`, và `LEFT JOIN ... ON ... AND 1 = 0` vẫn trả đủ 400 dòng với `c` NULL;
  - **LEFT → INNER**: bốn điều kiện bác bỏ (không còn `Left` trong plan) và bốn điều kiện không bác bỏ (còn `Left`, có dòng NULL); `ON` của inner join đến sau; chuỗi hai LEFT JOIN;
  - **lớp tương đương**: hằng qua một và hai khóa join (index scan `= 7` ở cả hai bảng), hai hằng mâu thuẫn, đẳng thức trong `ON` của LEFT JOIN không lan ra;
  - **bỏ join**: theo khóa chính, theo unique index, với `GROUP BY`; giữ khi dùng cột (danh sách ra, `WHERE ... IS NULL`, `ORDER BY`, `count(c.id)`), khi khóa không duy nhất, khi là inner join; chuỗi hai join bỏ được cả hai;
  - **ngẫu nhiên**: 150 câu ghép từ các mảnh trên (LEFT/INNER, điều kiện bác bỏ hoặc không, hằng, mâu thuẫn, cột được dùng hoặc không).
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm 4 dạng (LEFT JOIN với 7 kiểu `WHERE`, đẳng thức với hằng và mâu thuẫn, LEFT JOIN tự join có thể bỏ, hằng trong `ON` và `WHERE`), thêm `SET enable_rewrites` ngẫu nhiên. Script chạy lại EXPLAIN của mỗi câu join với `enable_rewrites = off` và đếm các plan khác nhau; `--require-all-joins` (CI) đỏ nếu không plan nào bị viết lại. 20 seed: 4.524 câu khớp SQLite, 621 plan join bị viết lại.
- Test cũ phải sửa: `joins.rs::merge_join_uses_existing_order` kiểm merge join trên `WHERE o.k = 5`. Giờ lớp tương đương biến nó thành `o.k = 5 AND i.k = 5`, không còn khóa join, nên không còn merge join (plan mới tốt hơn: hai index scan trên 5). Test giờ kiểm cả hai: với `$1` vẫn là merge join trên cột cố định, với hằng là hai index scan.
- Mutation testing: 18 mutant trên `rewrite.rs` và công tắc trong `plan.rs`, mỗi mutant chạy `rewrites`, `join_order`, `joins`, `cost_model`, `statistics`, `sql` và 5 seed của `sqlite_diff.py`. Lần đầu **15/18**, ba mutant sống, cả ba cho **kết quả sai**:
  - "khóa bị cố định bởi chính bảng đó" (`ON c.id = c.tag` coi là khóa duy nhất, nên mười dòng khớp thành một): không test nào có `ON` so một bảng với chính nó;
  - "cột `GROUP BY` không tính là được dùng": không test nào nhóm theo cột của bảng LEFT;
  - "`FALSE OR x` thành `FALSE`": không test nào có hằng sai bên trái một OR.

  Thêm ba trường hợp đó vào test (và dạng `(1 = 2 OR ...)` vào `sqlite_diff.py`): **18/18**. Khác M4: ở đây mutant sống không phải plan tệ hơn mà là kết quả sai, vì mỗi phép viết lại là một khẳng định "hai câu này bằng nhau", và một khẳng định sai thì trả dòng sai.

## Câu hỏi tự kiểm tra

1. Vì sao `WHERE c.tag = 3 OR a.k = 1` không cho đổi `a LEFT JOIN c` thành inner join, còn `WHERE c.tag = 3 OR c.tag = 4` thì cho? Viết một dòng dữ liệu cho thấy đổi trong trường hợp đầu là sai.
2. `a LEFT JOIN b ON b.a_id = a.id AND 1 = 0`: vì sao `1 = 0` không được thành bộ lọc một lần? Kết quả đúng là gì?
3. Lớp tương đương `a.c_id = c.id AND c.id = 7` được viết thành `a.c_id = 7 AND c.id = 7`. Vì sao phép viết lại **bỏ** `a.c_id = c.id` chứ không giữ nó lại bên cạnh? Điều gì xảy ra với ước lượng số dòng nếu giữ?
4. Bỏ `LEFT JOIN p ON p.id = i.product_id` cần ba điều. Với mỗi điều, cho một câu mà thiếu nó thì bỏ join cho kết quả sai.
5. Gấp `1 / 0` lúc lập kế hoạch thì báo lỗi ngay; loopdb để nguyên. Cho một câu mà hai cách cho kết quả khác nhau (một báo lỗi, một không). Cách nào đúng theo chuẩn SQL?
6. Vì sao phép LEFT → INNER duyệt từ join cuối lên đầu? Cho một ví dụ mà duyệt từ đầu xuống sẽ bỏ lỡ.

## Bài tập

1. **Thêm hàm strict.** Thêm `nullif(a, b)` vào loopdb. Nó có strict không (NULL khi một tham số NULL)? Sửa `nullish` cho đúng, và viết test cho cả hai hướng (bác bỏ và không bác bỏ).
2. **Tham số làm hằng của lớp.** Cho `a.x = $1` làm hằng của lớp. Hai tham số trong một lớp (`a.x = $1 AND b.y = $2` qua `a.x = b.y`) không so được lúc lập kế hoạch: sinh gì? (Gợi ý: `$1 = $2` là một bộ lọc một lần.)
3. **Lớp không có hằng.** Giữ các lớp `a.x = b.y = c.z` trong planner, và ở mỗi bước của DP (loopdb 19) sinh **một** đẳng thức giữa bảng mới và một thành viên đã join. Kiểm bằng `the_chosen_order_is_the_cheapest` rằng plan vẫn bằng vét cạn, và tìm một câu mà nó nhanh hơn bản hiện tại.
4. **Bỏ inner join theo khóa ngoại.** `SELECT o.id FROM orders o JOIN customers c ON c.id = o.cust_id`: nếu `o.cust_id` là `NOT NULL` và có ràng buộc khóa ngoại tới `customers.id`, join không bỏ dòng nào và có thể bỏ. loopdb chưa có khóa ngoại. Thêm `REFERENCES` vào `CREATE TABLE` (chỉ ghi vào catalog, không kiểm), rồi viết phép bỏ join này. Vì sao nó nguy hiểm nếu ràng buộc không được kiểm?
5. **Đẩy điều kiện qua GROUP BY.** `SELECT g, count(*) FROM t GROUP BY g HAVING g > 3` tương đương với `WHERE g > 3` trước khi gộp. Viết phép chuyển các điều kiện `HAVING` chỉ dùng cột nhóm (không dùng hàm gộp) xuống `WHERE`, và đo.
