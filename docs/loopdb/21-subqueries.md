# loopdb 21: Subquery thành semi-join và anti-join

[Mục lục tài liệu](../README.md) · [loopdb 20: viết lại truy vấn](20-rewrites.md) · [loopdb 19: thứ tự join](19-join-order.md) · [loopdb 18: hash join, merge join](18-join-methods.md)

Code: [parser.rs](../../loopdb/src/sql/parser.rs) (`subquery`), [plan.rs](../../loopdb/src/sql/plan.rs) (phạm vi tên trong `Binder`, `sublink`, `check_flattenable`, bước 1b và 2 của `plan_select`), [exec.rs](../../loopdb/src/sql/exec.rs) (`join_level`), [cost.rs](../../loopdb/src/sql/cost.rs) và [join_order.rs](../../loopdb/src/sql/join_order.rs) (số dòng), [rewrite.rs](../../loopdb/src/sql/rewrite.rs) (phép 6), [authz.rs](../../loopdb/src/sql/authz.rs) (quyền trên bảng của subquery), công cụ đo [subquery_bench.rs](../../loopdb/examples/subquery_bench.rs), test [subqueries.rs](../../loopdb/tests/subqueries.rs), [privileges.rs](../../loopdb/tests/privileges.rs), [fuzz.rs](../../loopdb/tests/fuzz.rs) và [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M5b, nửa sau của M5. M5a viết lại một câu đã có thành câu tương đương. M5b nhận một dạng câu mới, subquery trong `WHERE`, và viết nó thành một dạng join mà M2–M4 đã biết chạy và chọn.

## 0. Vì sao cần

Subquery là cách viết tự nhiên của "có hay không":

```sql
SELECT c.id FROM customers c
WHERE EXISTS (SELECT 1 FROM orders o WHERE o.cust_id = c.id AND o.day = 7);
```

Trước M5b, loopdb báo lỗi cú pháp ở `EXISTS`. Muốn kết quả đó phải viết bằng join:

```sql
SELECT c.id FROM customers c JOIN orders o ON o.cust_id = c.id
WHERE o.day = 7 GROUP BY c.id;
```

Câu join này khó đọc hơn, và chỉ đúng nhờ `GROUP BY`: một khách hàng có hai đơn ngày 7 sẽ ra hai lần. Câu "không có" còn khó hơn: `LEFT JOIN ... WHERE o.id IS NULL`.

Cách chạy đúng theo nghĩa đen là chạy lại subquery cho từng dòng ngoài. PostgreSQL gọi cách này là SubPlan. Nó đúng, nhưng chỉ đi được một chiều: luôn duyệt bảng ngoài, rồi tra bảng trong một lần cho mỗi dòng. M5b viết subquery thành một **semi-join** hay **anti-join**: một level join như mọi level khác, có thể chạy bằng nested loop, hash hay merge.

Đo trên Linux (WSL) bằng [subquery_bench.rs](../../loopdb/examples/subquery_bench.rs), trung vị 5 lần. Mỗi câu chạy ba cách, và ba cách phải trả cùng các dòng:
- **planned**: planner tự chọn;
- **per row**: chỉ cho nested loop (`SET enable_hashjoin = off`, `enable_mergejoin = off`), tức đúng cách "chạy subquery cho từng dòng", có index và dừng ở dòng khớp đầu tiên;
- **as join**: cách viết tay không có subquery.

| câu | 20.000 orders: planned / per row / as join | 100.000 orders: planned / per row / as join |
|---|---|---|
| `EXISTS`: khách có đơn ngày 7 | 3,45 / 18,47 / 3,44 ms | 16,90 / 154,43 / 18,30 ms |
| `EXISTS`: khách vùng 3 có đơn | 0,40 / 0,38 / 0,77 ms | 2,11 / 1,96 / 5,18 ms |
| `NOT EXISTS`: khách không có đơn trước ngày 30 | 3,87 / 15,80 / 4,60 ms | 20,49 / 93,55 / 20,71 ms |
| `IN` trên khóa duy nhất: đơn của khách vùng 3 | 0,94 / 0,70 / 1,16 ms | 4,68 / 5,04 / 4,96 ms |
| `NOT IN`: đơn không có món số lượng 5 | 29,94 / 66,72 / 26,19 ms | 166,12 / 348,59 / 211,48 ms |

Đọc bảng:
- **Dòng 1 và 3**: có 10.000 khách hàng, nhưng chỉ 274 đơn ngày 7. Hash semi-join hay merge semi-join đọc `orders` một lần. Chạy từng dòng phải tra index 10.000 lần. Chênh 4–9×.
- **Dòng 2**: chỉ có 200 khách vùng 3, nên tra index 200 lần là cách tốt nhất. Planner chọn đúng nested loop, và hai cột đầu như nhau. Cách viết join chậm hơn vì phải đọc **mọi** đơn của mỗi khách rồi `GROUP BY`. Semi-join dừng ở đơn đầu tiên.
- **Dòng 4**: `c.id` là khóa chính, nên mỗi đơn khớp nhiều nhất một khách. Semi-join khi đó chính là inner join, và inner join thì đổi chỗ được (§7). Trước phép 6, planner chạy hash semi-join qua cả 20.000 đơn, chậm gấp 5 lần câu join viết tay (đo trên Windows: 16,9 so với 3,3 ms). Bây giờ nó bắt đầu từ 40 khách hàng, như câu viết tay.

## 1. Semi-join và anti-join

Join thường trả mỗi cặp (dòng ngoài, dòng trong khớp) một lần. Hai kiểu join mới chỉ trả **dòng ngoài**, mỗi dòng nhiều nhất một lần:

- **semi-join** `A ⋉ B`: dòng của `A` có **ít nhất một** dòng `B` khớp;
- **anti-join** `A ▷ B`: dòng của `A` **không có** dòng `B` nào khớp.

Bốn dạng câu thành hai kiểu này:

| SQL | thành | điều kiện khớp |
|---|---|---|
| `EXISTS (SELECT ... FROM t WHERE w)` | semi | `w` |
| `NOT EXISTS (...)` | anti | `w` |
| `x IN (SELECT y FROM t WHERE w)` | semi | `y = x AND w` |
| `x NOT IN (SELECT y FROM t WHERE w)` | anti | `(y = x OR y IS NULL OR x IS NULL) AND w` (§4) |

`NOT NOT EXISTS` là `EXISTS`. `NOT (x IN (...))` là `x NOT IN (...)` ([`sublink`](../../loopdb/src/sql/plan.rs)).

Semi-join không phải inner join. Với `IN`, `q` có hai dòng `y = 1`. `p.x IN (SELECT y FROM q)` trả dòng `x = 1` của `p` **một** lần. Còn `p JOIN q ON q.y = p.x` trả hai lần. Test `exists_and_in_return_each_outer_row_once` kiểm đúng điểm này.

## 2. Làm phẳng: chỉ conjunct cấp cao nhất của WHERE

Một subquery chỉ thành join được khi nó **lọc** dòng ngoài: là một vế AND ở cấp cao nhất của `WHERE`. Hàm `ast_conjuncts` tách `WHERE` thành các vế AND. Vế nào là subquery thì thành một nguồn Semi/Anti, nối **sau** các bảng của FROM. Các vế còn lại bind như cũ.

Những chỗ khác báo `0A000` (not supported):

- **Trong OR**: `WHERE id = 1 OR EXISTS (...)`. Một dòng không khớp subquery vẫn qua được nhờ vế kia. Một level join thì chỉ loại dòng, không "cứu" được dòng.
- **Trong danh sách SELECT** (scalar subquery): `SELECT (SELECT v FROM t)`. Câu này phải báo lỗi `21000` khi subquery trả hơn một dòng, và cần một kiểu join khác (left join kèm kiểm số dòng).
- **Subquery lồng nhau**, **subquery có JOIN**, **GROUP BY / HAVING**, **LIMIT / OFFSET**, **hàm gộp**. `EXISTS (SELECT count(*) FROM t WHERE ...)` luôn TRUE, vì hàm gộp không có GROUP BY luôn trả một dòng. Làm phẳng nó thành semi-join trên `t` sẽ sai khi `t` không có dòng khớp. Danh sách điều kiện ở [`check_flattenable`](../../loopdb/src/sql/plan.rs).
- **Câu ngoài không có FROM**: `SELECT 1 WHERE EXISTS (...)`. Không có bảng ngoài để nối level join vào.
- **UPDATE / DELETE** có subquery. Quyền vẫn được kiểm (§8).

`IN` với subquery trả hai cột là `42601`, với kiểu không khớp (`x BIGINT IN (SELECT 'a' ...)`) là `42804`.

## 3. Phạm vi tên

Subquery có FROM riêng, và tên trong nó tìm **từ trong ra ngoài**:

```sql
SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE id = 12 AND nn = p.x)
--                                                   ^ q.id     ^ q.nn  ^ p.x
```

Cách làm:
- Mỗi cột trong `Binder` có thêm `scope`: 0 cho câu ngoài, `k + 1` cho subquery thứ `k`.
- `Binder.visible` là chuỗi phạm vi đang thấy, ví dụ `[0, k + 1]` khi bind subquery `k`.
- `resolve` duyệt chuỗi từ cuối về đầu.
  - Gặp tên bảng có trong một phạm vi thì chỉ tìm cột trong phạm vi đó. Đây là cách `FROM q p` bên trong che `p` bên ngoài.
  - Tìm thấy cột ở phạm vi ngoài là **tương quan** (correlation): điều kiện của subquery đọc dòng ngoài.

Hệ quả:
- Câu ngoài không thấy cột của subquery: `SELECT q.id FROM p WHERE EXISTS (SELECT 1 FROM q)` là `42P01`.
- Hai subquery không thấy nhau.
- `SELECT *` chỉ gồm cột câu ngoài (`c.scope == 0`).
- `x` của `x IN (...)` bind ở phạm vi ngoài, `y` ở phạm vi trong.

Về bố cục dòng, các cột subquery nằm sau các cột FROM trong dòng ghép (loopdb 19 §2), nên mọi code đọc dòng theo offset vẫn chạy như cũ.

## 4. NOT IN và NULL

Đây là chỗ dễ sai nhất. `x NOT IN (S)` là `x <> s1 AND x <> s2 AND ...`, theo logic ba giá trị:

| `x` | `S` | `x NOT IN (S)` |
|---|---|---|
| bất kỳ | rỗng | TRUE |
| không NULL, không có trong `S` | không có NULL | TRUE |
| không NULL, không có trong `S` | có NULL | **NULL** (`x <> NULL` là NULL) |
| có trong `S` | bất kỳ | FALSE |
| NULL | không rỗng | **NULL** |

`WHERE` chỉ giữ TRUE. Vậy một dòng qua anti-join khi và chỉ khi không có dòng nào của `S` thỏa `y = x OR y IS NULL OR x IS NULL`. Đó chính là điều kiện khớp loopdb dùng: anti-join "NULL-aware". `NOT EXISTS (... WHERE y = x)` thì khác: NULL không khớp gì, nên dòng `x` NULL **qua**. Test `not_in_follows_sql_null_rules` kiểm cả năm dòng của bảng, và `subqueries_match_their_definitions` so 60 câu ngẫu nhiên với định nghĩa này.

Điều kiện OR không có cột nào làm được khóa hash, nên anti-join NULL-aware chỉ chạy được bằng nested loop. Khi **cả hai vế chắc chắn không NULL**, điều kiện chỉ còn `y = x`, và hash hay merge chạy được:
- cột là `NOT NULL` hoặc thuộc khóa chính;
- với `x`, cột phải của một bảng **inner** trong FROM. Cột của bảng sau LEFT JOIN có thể là NULL do null-extension, dù khai báo `NOT NULL`.

Dòng `NOT IN` trong bảng §0 chạy hash anti-join vì `o.id` và `i.order_id` đều không NULL.

## 5. Thực thi

Trong [`join_level`](../../loopdb/src/sql/exec.rs), một level Semi/Anti:

1. Duyệt các dòng ứng viên như mọi level: nested loop (có index), bảng hash hay merge.
2. Ở dòng đầu tiên thỏa `ON` thì **dừng** level này. Một dòng khớp là đủ để quyết.
3. Sau vòng lặp, semi cho dòng ngoài đi tiếp nếu có khớp, anti cho đi nếu không có.
4. Không ai đọc cột của subquery sau đó (§3), nên giá trị còn sót trong dòng không quan trọng.

Mọi điều kiện của subquery nằm trong `ON`, nên `filters` của level luôn rỗng (`debug_assert`). Lý do: với anti-join, lọc **sau** khi khớp sẽ sai nghĩa. "Không có dòng nào thỏa `w`" không giống "dòng khớp không thỏa `w`".

## 6. Ước lượng

Gọi `r` là số dòng trong khớp trung bình cho mỗi dòng ngoài (như inner join, loopdb 17):

- semi: `outer × min(r, 1)`;
- anti: `outer × (1 − min(r, 1))`.

Ước lượng thô vì nó coi các lần khớp như dàn đều. Trong bảng §0, câu `NOT EXISTS` ước 333 dòng, thực tế 1.010. Khớp tập trung ở ít khách hàng thì nhiều khách không khớp hơn mức trung bình nói. PostgreSQL dùng cùng ý tưởng (`calc_joinrel_size_estimate`, `JOIN_SEMI`/`JOIN_ANTI`), thêm một hệ số `match_count` từ ndv của khóa join. Đây là bài tập 2.

## 7. Thứ tự join và hai phép viết lại

Nguồn Semi/Anti nằm sau FROM và **không đổi chỗ được**. Một semi-join đặt trước bảng ngoài của nó không có nghĩa. Vì vậy `join_order` chỉ tìm thứ tự cho dãy inner join đứng đầu (đến nguồn đầu tiên có `kind != Inner`); phần còn lại theo thứ tự viết, như LEFT JOIN (loopdb 19 §1).

Hai phép viết lại của M5a làm việc với các level mới:

- **LEFT → INNER qua semi-join** (phép 2). `a LEFT JOIN b ... WHERE EXISTS (SELECT 1 FROM q WHERE q.y = b.x)`: dòng `b` null-extension có `b.x` NULL, không bao giờ khớp, nên bị semi-join loại. `ON` của semi-join bác bỏ NULL như `ON` của một inner join đến sau. Anti-join thì không: dòng NULL không khớp, nên **qua** (test `a_semi_join_makes_a_left_join_inner`).
- **Semi-join trên khóa duy nhất là inner join** (phép 6, mới). Nếu `ON` cố định một khóa duy nhất của bảng subquery (khóa chính hay unique index, đủ mọi cột) vào giá trị bên ngoài, mỗi dòng ngoài khớp nhiều nhất một dòng. Một dòng khớp thì "ít nhất một" và "mỗi lần khớp" như nhau, nên `kind` đổi thành `Inner`, và M4 đổi chỗ được. Cột thừa của subquery không ra kết quả vì không ai thấy chúng (§3). Kiểm khóa duy nhất dùng chung hàm `unique_on` với phép bỏ join (phép 5). Anti-join không đổi được: inner join không diễn đạt được "không có".

## 8. Quyền và độ sâu

**Quyền.** `WHERE EXISTS (SELECT 1 FROM secret WHERE v = 42)` cho biết `secret` có dòng `v = 42` hay không, nên subquery cần quyền SELECT trên bảng của nó, ở mọi độ sâu và trong mọi câu lệnh (SELECT, EXPLAIN, UPDATE, DELETE, INSERT ... RETURNING). `select_tables` trong [authz.rs](../../loopdb/src/sql/authz.rs) duyệt mọi biểu thức của câu. Kiểm quyền chạy **trước** planner, nên cả subquery planner không hỗ trợ (`SELECT (SELECT v FROM secret) FROM pub`) cũng bị từ chối với `42501` chứ không phải `0A000`: người không có quyền không được biết câu đó có chạy được không.

**Độ sâu.** Parser đã giới hạn độ sâu biểu thức (`MAX_EXPR_DEPTH`, loopdb 10) để input lồng sâu báo `54001` chứ không tràn stack. Một subquery lồng cả một câu lệnh nên tính 8 mức (`SUBQUERY_LEVELS`).

Lần đầu chạy, test fuzz `deeply_nested_input_is_rejected_not_a_stack_overflow` (100.000 dấu `(`, **không có** subquery) **tràn stack** ở bản release. Nguyên nhân: compiler inline `subquery` → `select_body` vào `prefix`, nên một `Select` (một struct lớn) nằm trong frame của **mọi** mức biểu thức, kể cả mức không có subquery. Sửa bằng `#[inline(never)]` và trả `Box<Select>`. Bài học: giới hạn độ sâu chỉ an toàn khi kích thước frame cũng được giữ, và test với đúng stack 2 MiB của luồng server là thứ bắt được lỗi này. Test mới `nested_subqueries_are_bounded` kiểm hai việc:
- subquery lồng quá sâu bị parser từ chối;
- mức lồng sâu nhất parser nhận vẫn qua được kiểm quyền (chạy cả với người dùng thường) và binder (`0A000`) trên stack 2 MiB.

## 9. So với PostgreSQL

| | PostgreSQL | loopdb |
|---|---|---|
| `EXISTS`, `IN` → semi-join | có (`pull_up_sublinks`, prepjointree.c) | có, chỉ conjunct cấp cao nhất của WHERE |
| `NOT EXISTS` → anti-join | có | có |
| `NOT IN` → anti-join | **không** (đến bản 17): vì NULL, PostgreSQL giữ nó là SubPlan (thường hashed, cả tập `S` trong bộ nhớ) | anti-join NULL-aware; thành anti-join `=` khi hai vế không NULL (Oracle gọi là null-aware anti join) |
| semi-join → inner join | khi bên trong duy nhất, **hoặc** thêm bước khử trùng (`create_unique_path`, Unique/HashAgg) rồi join | chỉ khi khóa duy nhất |
| subquery tương quan không làm phẳng được | SubPlan chạy lại cho mỗi dòng | `0A000` |
| scalar subquery, subquery trong OR, lồng nhau | có | `0A000` |
| semi/anti-join đổi chỗ | có, trong giới hạn của join_collapse | không |

## 10. Giới hạn (cố ý)

> Sau M8 ([loopdb 24](24-subqueries.md)): các subquery không làm phẳng được không còn báo lỗi mà chạy bằng SubPlan; phép làm phẳng ở đây vẫn giữ cho những subquery thỏa các điều kiện dưới.

- Subquery chỉ có một bảng, không lồng, không GROUP BY, không LIMIT, không hàm gộp.
- Chỉ trong `WHERE` của `SELECT`, ở cấp AND cao nhất; câu ngoài phải có FROM.
- Không có SubPlan dự phòng. Thứ không làm phẳng được thì báo lỗi, không chạy chậm.
- Semi-join không khóa duy nhất thì không khử trùng để thành inner join (bài tập 3).
- Ước lượng anti-join thô (§6).

## 11. Kiểm chứng

- [subqueries.rs](../../loopdb/tests/subqueries.rs), 9 test:
  - mỗi dòng ngoài ra một lần dù khớp nhiều lần; `EXISTS` không tương quan (tất cả hoặc không gì); `NOT NOT`, `NOT (x IN ...)`; biểu thức ở cả hai vế `IN`;
  - **NULL**: năm dòng của bảng §4, tính tay; NOT IN trên hai cột NOT NULL không có `IS NULL` trong plan;
  - **phạm vi tên**: cột không ghi bảng lấy từ subquery, alias bên trong che bên ngoài, câu ngoài không thấy subquery (`42P01`, `42703`), `SELECT *`, hai subquery không thấy nhau;
  - **lỗi**: 13 câu không hỗ trợ hoặc sai với SQLSTATE đúng;
  - **plan**: Nested Loop Semi Join với index khi ít dòng ngoài, Semi/Anti Join khi nhiều, kết quả như nhau với cả ba cách join;
  - **LEFT → INNER** qua `EXISTS`, còn `NOT EXISTS` thì giữ LEFT;
  - **khóa duy nhất**: `IN` trên khóa chính và `EXISTS` trên unique index thành inner join (bắt đầu từ khách hàng, tra index `orders`), giống kết quả khi tắt viết lại; khóa không duy nhất và anti-join thì giữ;
  - **ước lượng**: số dòng ước của `EXISTS` và `NOT EXISTS` trên cùng điều kiện cộng lại bằng số dòng ngoài, có và không có join đứng trước;
  - **ngẫu nhiên**: 60 câu so với định nghĩa (`EXISTS` = join + GROUP BY, `EXISTS` + `NOT EXISTS` = cả bảng, `IN` = `EXISTS` với `=`, `NOT IN` theo bảng §4).
- [privileges.rs](../../loopdb/tests/privileges.rs) `subqueries_need_select_on_their_tables`: 7 câu bị từ chối khi chỉ có quyền trên bảng ngoài, qua khi được GRANT.
- [fuzz.rs](../../loopdb/tests/fuzz.rs) `nested_subqueries_are_bounded` (§8).
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm 4 dạng: `IN`/`NOT IN` với vế ngoài có NULL, với vế trong có NULL hoặc là khóa duy nhất, `EXISTS`/`NOT EXISTS` tương quan bốn kiểu, tự tương quan, không tương quan, trên một join hay LEFT JOIN. Script đếm các plan có Semi và Anti Join; `--require-all-joins` (CI) đỏ nếu một trong hai không chạy lần nào. 20 seed: **4.518 câu khớp SQLite**, 346 semi-join, 351 anti-join.
- Mutation testing: 22 mutant trên executor, binder, NOT IN, phạm vi tên, kiểm quyền, hai phép viết lại và parser. Mỗi mutant chạy `subqueries`, `privileges`, `rewrites`, hai test độ sâu của `fuzz`, `join_order`, `joins`, `sql` và 5 seed của `sqlite_diff.py`. Lần đầu **19/22**, ba mutant sống:
  - "anti-join ước số dòng như semi-join", trong `cost.rs` và trong `join_order.rs`: không test nào nhìn số dòng ước của anti-join. Kết quả vẫn đúng, chỉ plan có thể tệ hơn. Thêm test ước lượng ở trên. Mutant trong `join_order.rs` là **bản sao** của công thức trong `cost.rs`, chỉ dùng cho trọng số LIMIT nên test khó chạm tới. Thay vì viết test cho nó, bỏ bản sao: hai nơi gọi chung `cost::join_rows`. Một công thức, một test.
  - "subquery chỉ tính 1 mức độ sâu" (thay vì 8) vẫn sống, và được giữ là mutant sống. Sau khi sửa frame (§8), mức lồng sâu nhất parser nhận vẫn chạy được trên stack 2 MiB với cả 1 mức. Số 8 là biên an toàn cho các frame lớn hơn của câu lệnh, chưa có test nào cần đến. Một test chỉ để ghim hằng số này sẽ là test vòng tròn.

  Sau đó: **20/21**.
- Bộ test đầy đủ (release) xanh trên Windows và Linux.

## Câu hỏi tự kiểm tra

1. `p.x NOT IN (SELECT q.y FROM q)` với `q.y` có một dòng NULL trả gì? Còn `NOT EXISTS (SELECT 1 FROM q WHERE q.y = p.x)`? Giải thích bằng logic ba giá trị.
2. Vì sao `EXISTS (SELECT count(*) FROM t WHERE w)` không được làm phẳng thành semi-join trên `t` với `w`? Câu đó luôn trả gì?
3. Một semi-join và một inner join khác nhau ở đâu? Khi nào chúng cho cùng kết quả, và vì sao điều đó cho phép đổi thứ tự join?
4. `a LEFT JOIN b ON ... WHERE b.nn NOT IN (SELECT c.k FROM c)` với `b.nn` và `c.k` đều `NOT NULL`. Vì sao loopdb vẫn dùng điều kiện NULL-aware? Cho một dòng mà anti-join `=` thường sẽ trả sai.
5. Vì sao mọi điều kiện của subquery phải nằm trong `ON` của level anti-join chứ không ở `filters` (lọc sau khi khớp)? Cho một ví dụ hai dòng.
6. Một giới hạn độ sâu biểu thức đúng (đếm từng mức) vẫn để tràn stack sau khi thêm subquery. Vì sao? Cách nào phát hiện được lỗi này trước khi lên production?

## Bài tập

1. **Scalar subquery.** Hỗ trợ `SELECT c.id, (SELECT max(o.day) FROM orders o WHERE o.cust_id = c.id) FROM customers c`. Gợi ý: một level LEFT JOIN lên kết quả gộp theo `cust_id`, hoặc một SubPlan chạy cho mỗi dòng. Phải báo `21000` khi subquery không có hàm gộp và trả hơn một dòng.
2. **Ước lượng anti-join tốt hơn.** Với khóa `o.cust_id = c.id`, dùng ndv của `o.cust_id` (sau bộ lọc của subquery) để ước số khách **có** khớp: `min(ndv, outer)`. So với ước lượng hiện tại trên câu `NOT EXISTS` của bảng §0 (333 so với thực tế 1.010).
3. **Khử trùng để thành inner join.** `c.id IN (SELECT o.cust_id FROM orders o WHERE o.day = 7)`: `o.cust_id` không duy nhất, nhưng 274 đơn ngày 7 thì ít. Viết lại thành `JOIN (SELECT DISTINCT o.cust_id ...)`, tức thêm một bước gộp trước join, rồi cho cost model chọn giữa hai cách (`create_unique_path` của PostgreSQL). Khi nào cách mới thắng?
4. **Subquery trong UPDATE / DELETE.** `DELETE FROM orders WHERE cust_id IN (SELECT id FROM customers WHERE region = 3)`. Việc kiểm quyền đã có. Cần gì ở planner của DML? Câu nào cần cẩn thận khi bảng trong subquery chính là bảng bị sửa (`DELETE FROM t WHERE id IN (SELECT ... FROM t)`)?
5. **Subquery lồng nhau.** Cho phép `EXISTS` trong `WHERE` của một subquery. Phạm vi tên đã là một chuỗi (`visible`), nên phần nào khó? (Gợi ý: semi-join của subquery trong phải nằm **trong** level của subquery ngoài, không phải sau FROM.)
