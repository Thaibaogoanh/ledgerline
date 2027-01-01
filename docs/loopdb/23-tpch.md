# loopdb 23: TPC-H (một phần)

[Mục lục tài liệu](../README.md) · [loopdb 22: thực thi theo vector](22-vectorized.md) · [loopdb 20: viết lại truy vấn](20-rewrites.md) · [loopdb 19: thứ tự join](19-join-order.md)

Code:
- [tests/tpch_data/mod.rs](../../loopdb/tests/tpch_data/mod.rs): bộ sinh dữ liệu và 10 câu truy vấn;
- [tests/tpch.rs](../../loopdb/tests/tpch.rs): test;
- [examples/tpch.rs](../../loopdb/examples/tpch.rs): đo và in kế hoạch;
- [tests/diff/tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py): so với SQLite;
- [rewrite.rs](../../loopdb/src/sql/rewrite.rs): tách phần chung của OR, bộ lọc suy ra;
- [parser.rs](../../loopdb/src/sql/parser.rs), [plan.rs](../../loopdb/src/sql/plan.rs), [exec.rs](../../loopdb/src/sql/exec.rs): `CASE`, `SelectPlan::decode`, quét lá theo lô;
- [vector.rs](../../loopdb/src/sql/vector.rs): `scan` dùng chung;
- [loopdb-server.rs](../../loopdb/src/bin/loopdb-server.rs): `--cache-mib`.

Đây là milestone M7, bài cuối của hướng query engine. M1–M6 xây từng phần riêng lẻ: thống kê, cost model, ba cách join, thứ tự join, viết lại truy vấn, subquery, executor theo vector. M7 chạy một benchmark thật lên tất cả các phần đó cùng lúc, đo xem loopdb chậm ở đâu, sửa những chỗ sửa được với giá rẻ, và ghi lại thẳng thắn phần còn lại.

## 0. TPC-H là gì, và kết quả

TPC-H là benchmark "decision support" của Transaction Processing Performance Council:
- **8 bảng**: một công ty bán buôn với khách hàng, đơn hàng, dòng hàng, linh kiện, nhà cung cấp, quốc gia và vùng;
- **22 câu truy vấn** phân tích: gộp nhóm trên vài triệu dòng, join 2–8 bảng, subquery tương quan, `EXISTS`/`NOT EXISTS`, `CASE`, `LIKE`;
- **scale factor (SF)**: SF 1 là khoảng 1 GB, với 6 triệu dòng `lineitem`.

Mọi hệ quản trị cơ sở dữ liệu lớn đều đo bằng nó. Các lỗi tối ưu hóa nổi tiếng cũng thường được tìm thấy qua nó: Q19 bên dưới là một ví dụ, Q17/Q20 là bài kiểm tra kinh điển cho việc khử tương quan subquery.

Số liệu ở đây **"derived from TPC-H"**, không phải kết quả TPC-H. Kết quả chính thức cần `dbgen` của TPC, đủ 22 câu, một bên kiểm toán, và phải tuân luật công bố của TPC. Ở đây dữ liệu do bộ sinh riêng tạo ra, và các kiểu dữ liệu được đổi (§1). Vì vậy **không so được** với bảng xếp hạng của TPC, và cũng không so được với con số TPC-H của hệ thống khác.

Kết quả, đo trên Linux (WSL, 16 nhân, không tải khác), SF 0.1 (600.050 dòng `lineitem`), trung vị 7 lần chạy, trong một process (không qua mạng):

| câu | loopdb, executor cũ (`enable_vectorized = off`) | loopdb sau M7 | SQLite 3.45 (trong bộ nhớ) |
|---|---|---|---|
| Q1 | 706 ms | 238 ms | 479 ms |
| Q3 | 187 ms | 124 ms | 89 ms |
| Q4 | 102 ms | 55 ms | 24 ms |
| Q5 | 244 ms | 211 ms | 294 ms |
| Q6 | 472 ms | 208 ms | 52 ms |
| Q10 | 181 ms | 143 ms | 124 ms |
| Q12 | 473 ms | 330 ms | 172 ms |
| Q14 | 393 ms | 208 ms | 798 ms |
| Q19 | vài phút nếu không có §2.2 | 31 ms | 7,5 ms |
| Q21 | 148 ms | 132 ms | 64 ms |

Ba cột đo ở ba chỗ. Hai cột loopdb đầu đo trong một process. Cột SQLite lấy từ `tpch_diff.py` (§5): SQLite chạy trong process Python, còn loopdb ở đó đi qua giao thức PostgreSQL và cho số gần như cột giữa. Hai lần chạy cả bộ lệch nhau khoảng ±10% (§4).

Tóm tắt:
- loopdb **nhanh hơn SQLite ở 3 câu**: Q1 (engine vector, M6), Q5 (hash join, M3), Q14 (merge join).
- **Ngang** ở Q10.
- **Chậm hơn 1,4–4 lần** ở 6 câu còn lại. Lý do ở §5.
- Q12, Q14 và Q19 trước M7 không chạy được (thiếu `CASE`, và Q19 cần vài phút).

## 1. Đưa TPC-H vào loopdb

### 1.1. Kiểu dữ liệu

loopdb chỉ có `BIGINT`, `TEXT` và `BOOLEAN`, còn TPC-H dùng `DECIMAL(15,2)` và `DATE`. Cách đổi kiểu:

| TPC-H | loopdb | Câu truy vấn viết thành |
|---|---|---|
| `l_extendedprice 901.00` | `90100` (cent) | như cũ |
| `l_discount 0.05`, `l_tax 0.08` | `5`, `8` (phần trăm) | `price * (1 - discount)` → `price * (100 - discount)` |
| `DATE '1994-01-01'` | `TEXT '1994-01-01'` | so sánh chuỗi ISO cho cùng thứ tự với ngày |
| `date '1998-12-01' - interval '90' day` | tính sẵn: `'1998-09-02'` | hằng số |
| `avg(x)` | `sum(x) * 100 / count(*)` | hai chữ số thập phân, cắt bớt |

Kết quả vì thế là số nguyên, có đơn vị lạ: `sum_charge` của Q1 tính bằng 10⁻⁶ đô la. Nhưng là **cùng một phép toán số nguyên** ở loopdb và SQLite, nên hai bên so với nhau từng chữ số được. Ở SF 1, `sum(l_extendedprice * (100 - l_discount) * (100 + l_tax))` vào khoảng 2·10¹⁷, vẫn dưới giới hạn của `BIGINT` (9,2·10¹⁸).

### 1.2. Dữ liệu

[mod.rs](../../loopdb/tests/tpch_data/mod.rs) theo các phân phối của spec TPC-H (bản 3, §4.2):
- 25 quốc gia và 5 vùng cố định;
- công thức khóa của `partsupp` và giá `p_retailprice`;
- khóa đơn hàng thưa: chỉ 8 trong mỗi 32 số được dùng;
- một phần ba khách hàng không có đơn nào;
- 1–7 dòng mỗi đơn;
- quy tắc ngày: ship sau đặt 1–121 ngày, nhận sau ship 1–30 ngày;
- `l_returnflag` theo ngày nhận so với 1995-06-17;
- các danh sách từ của `p_type`, `p_container`, `l_shipmode`, và 92 màu của `p_name`.

Bộ sinh dùng RNG riêng (splitmix64) chứ không phải `dbgen`, nên các dòng khác với dòng của `dbgen`, và đáp án khác đáp án chính thức.

Bộ sinh còn tìm ra một chỗ của spec. Công thức `ps_suppkey = (ps_partkey + i × (S/4 + (ps_partkey−1)/S)) mod S + 1` giả định có nhiều nhà cung cấp. Ở SF 0.005 chỉ có S = 50, và hai trong bốn nhà cung cấp của một linh kiện có thể trùng nhau, nên lần nạp đầu đã gặp `duplicate key ... partsupp_pkey`. Sửa: khi trùng thì lấy nhà cung cấp kế tiếp còn trống.

### 1.3. 10 câu chạy được, 12 câu chưa

> Sau M8 ([loopdb 24](24-subqueries.md) §7): cả 22 câu chạy được và khớp SQLite.

10 câu chạy được: Q1, Q3, Q4, Q5, Q6, Q10, Q12, Q14, Q19, Q21. Tham số là bộ "validation" của spec: Q1 `DELTA = 90`, Q3 `BUILDING` / `1995-03-15`, Q5 `ASIA` / 1994, Q19 `Brand#12/23/34`, Q21 `SAUDI ARABIA`, v.v.

Ngoài việc đổi kiểu, câu truy vấn chỉ thay đổi ở một chỗ: thêm một khóa cuối vào `ORDER BY` khi có thể hòa. Ví dụ Q3 thêm `l_orderkey` sau `revenue DESC, o_orderdate`. Khi hòa, thứ tự (và do đó `LIMIT`) không xác định, nên hai hệ thống đúng cả hai vẫn có thể cho khác nhau.

12 câu chưa chạy, và cái mỗi câu cần:

| câu | cần |
|---|---|
| Q2, Q17 | scalar subquery tương quan (`min`, `avg` trên bảng con) |
| Q7, Q8, Q9 | subquery trong FROM, `extract(year)` |
| Q11 | scalar subquery trong HAVING |
| Q13 | subquery trong FROM, LEFT JOIN có điều kiện lọc trong ON, rồi đếm trên kết quả |
| Q15 | view (hoặc `WITH`) |
| Q16 | `count(DISTINCT)`, `NOT IN` trên subquery có LIKE |
| Q18 | `IN (SELECT ... GROUP BY ... HAVING)` |
| Q20 | IN lồng nhau, scalar subquery |
| Q22 | `substring`, scalar subquery, `NOT EXISTS` |

Phần lớn là một việc: **subquery ở chỗ khác ngoài `WHERE` cấp cao nhất**. M5b chỉ làm `EXISTS`/`IN` ở đó (loopdb 21 §6). Bước tiếp là khử tương quan subquery vô hướng ("magic sets", hay cách của Neumann và Kemper, *Unnesting Arbitrary Queries*, BTW 2015), và cho phép subquery trong FROM (derived table). Đó là bài tập 1–2.

## 2. Ba thứ TPC-H đòi mà loopdb chưa có

### 2.1. `CASE` (Q12, Q14)

Q12 đếm số dòng ưu tiên cao bằng `sum(CASE WHEN o_orderpriority = '1-URGENT' OR ... THEN 1 ELSE 0 END)`. Q14 tính tỷ lệ doanh thu từ hàng `PROMO` bằng một `CASE` trong `sum`. loopdb đã có `coalesce` nhưng chưa có `CASE`.

- **Cú pháp**: `CASE WHEN c THEN v ... [ELSE e] END` (searched) và `CASE x WHEN a THEN v ...` (simple). `case`, `when`, `then`, `else`, `end` thành từ khóa dành riêng, như ở PostgreSQL.
- **Bind**: simple CASE thành `CASE WHEN x = a`. Vì vậy `CASE x WHEN NULL` không bao giờ khớp, đúng như chuẩn SQL (`x = NULL` là NULL, không phải TRUE). Mọi nhánh phải cùng một kiểu. `CASE WHEN c THEN 1 ELSE 'a' END` là lỗi `42804`, như PostgreSQL. NULL và tham số lấy kiểu của các nhánh còn lại.
- **Chạy**: tính điều kiện theo thứ tự và dừng ở điều kiện TRUE đầu tiên. Chỉ nhánh được chọn mới được tính, nên `CASE WHEN x = 0 THEN 0 ELSE 100 / x END` không bao giờ chia cho 0. Đây là cách duy nhất trong SQL để chắc chắn một biểu thức không được tính.
- **Gấp hằng số**: bỏ nhánh có điều kiện hằng FALSE hoặc NULL. Nhánh có điều kiện hằng TRUE trở thành ELSE, và các nhánh sau nó bị bỏ. Không còn nhánh nào thì cả biểu thức là ELSE.

### 2.2. Tách phần chung của OR (Q19)

Q19 viết điều kiện join **trong từng nhánh** của một OR:

```sql
WHERE (p_partkey = l_partkey AND p_brand = 'Brand#12' AND ... AND l_shipinstruct = 'DELIVER IN PERSON')
   OR (p_partkey = l_partkey AND p_brand = 'Brand#23' AND ... AND l_shipinstruct = 'DELIVER IN PERSON')
   OR (p_partkey = l_partkey AND p_brand = 'Brand#34' AND ... AND l_shipinstruct = 'DELIVER IN PERSON')
```

Với planner, đây là một điều kiện duy nhất trên hai bảng, không phải phép bằng nào cả. Không có khóa nào cho hash join, merge join hay index, nên planner chỉ còn cách nested loop qua `lineitem × part`. Ở SF 0.005 (30.000 × 1.000 cặp), câu này chạy **77 giây**.

Phép viết lại: `(a AND b) OR (a AND c)` → `a AND (b OR c)`. Thuật toán:
1. Tách OR thành các nhánh, và mỗi nhánh thành các conjunct.
2. Phần chung là các conjunct có trong mọi nhánh. `x = y` và `y = x` được coi là một.
3. Nếu có phần chung: các conjunct chung đứng riêng, và OR chỉ giữ phần còn lại của mỗi nhánh.
4. Nếu một nhánh không còn gì (`a OR (a AND b)`), cả OR chỉ còn `a`.

Với Q19, có ba conjunct chung: `p_partkey = l_partkey`, `l_shipmode IN (...)`, `l_shipinstruct = ...`. Có cả một conjunct chung ít ai ngờ tới: `p_size >= 1`, nửa dưới của ba `BETWEEN 1 AND n` (binder đổi BETWEEN thành `>= AND <=`). Sau đó join order (loopdb 19) có một phép bằng để hash join, và hai bộ lọc của `lineitem` được đẩy xuống lần quét `lineitem`.

**Vì sao vẫn đúng với NULL.** Logic ba giá trị của SQL (logic Kleene) vẫn có tính phân phối: `(a ∧ b) ∨ (a ∧ c) = a ∧ (b ∨ c)` với mọi a, b, c trong {TRUE, FALSE, NULL}. Phép hút `a ∨ (a ∧ b) = a` cũng vậy. Thử với a = NULL, b = TRUE: vế trái là NULL ∨ NULL = NULL, vế phải là NULL.

**Vì sao chỉ khi OR không thể lỗi.** Thứ tự tính thay đổi: `a` được tính một lần, và trước. Chuẩn SQL không quy định thứ tự tính, nhưng loopdb giữ lỗi như trước khi viết lại (loopdb 20 §2). `never_fails` trả về kiểu của một biểu thức chỉ khi nó chắc chắn không lỗi:
- so sánh giữa hai giá trị cùng kiểu;
- AND/OR/NOT trên boolean;
- `IS NULL`, `IN`, `LIKE` trên text, `||`, các hàm text, `COALESCE`, `CASE`, khi ghép từ các phần như trên.

Số học (tràn, chia cho 0), CAST và tham số (kiểu chỉ biết lúc chạy) thì không. Test `common_parts_of_an_or_are_factored_out` có một OR chứa `b.v / a.k`: nó không bị tách, và kết quả (lỗi `22012`) giống hệt khi tắt các phép viết lại.

### 2.3. Bộ lọc suy ra từ OR (Q19)

Sau §2.2, Q19 chạy bằng hash join. Nhưng nó vẫn quét hết `lineitem` (600.000 dòng ở SF 0.1) để giữ khoảng 2.000 dòng. SQLite chạy câu này trong **0,3 ms** ở SF 0.01. `EXPLAIN QUERY PLAN` của nó cho thấy cách làm: duyệt `part`, với mỗi linh kiện thì tìm dòng hàng qua index `lineitem_part`. SQLite nhận ra rằng **phần của mỗi nhánh chỉ nói về `part`** (`p_brand = ... AND p_container IN ... AND p_size <= ...`), ghép bằng OR, sẽ lọc `part` còn vài dòng.

Phép suy ra: từ một OR trên nhiều bảng, với mỗi bảng `t` mà **mọi** nhánh đều có ít nhất một conjunct chỉ trên `t`, lấy:

```
(phần-của-t ở nhánh 1) OR (phần-của-t ở nhánh 2) OR ...
```

Một dòng của `t` bị bộ lọc này loại thì trượt mọi nhánh, nên OR loại mọi dòng ghép được từ nó. Bộ lọc được **thêm vào** danh sách điều kiện, còn OR vẫn giữ nguyên, nên kết quả không thể đổi. Bộ lọc chỉ loại sớm những dòng mà OR sẽ loại. PostgreSQL có đúng phép này: `extract_restriction_or_clauses` trong `orclauses.c`, từ bản 9.5.

Với Q19, có hai bộ lọc suy ra: một trên `part` (brand/container/size của ba nhánh) và một trên `lineitem` (ba khoảng `l_quantity`). Thống kê (loopdb 16) ước lượng bộ lọc trên `part` giữ 5 trên 2.000 dòng. Join order vì vậy chọn **đúng kế hoạch của SQLite**:

```
Nested Loop
  ->  Seq Scan on part
        Filter: part.p_size >= 1 AND ((p_brand = 'Brand#12' AND p_container IN (...) AND p_size <= 5) OR (...) OR (...))
  ->  Index Scan using lineitem_part on lineitem  (cond: l_partkey = part.p_partkey)
        Filter: ... AND (the original OR)
```

**Lần thử đầu sai, và test bắt được.** Lần đầu, bộ lọc được suy ra từ cả những OR có phần có thể lỗi, chỉ giữ lại các conjunct không lỗi. Test về lỗi ở §2.2 đỏ ngay. Với `(a.k <> 0 AND b.v / a.k > 0) OR (b.v / a.k > 0 AND a.k > 100)` và một dòng có `a.k = 0`:
- câu gốc: nhánh 1 dừng ở `a.k <> 0`, nhánh 2 chia cho 0, nên báo lỗi;
- sau khi suy ra bộ lọc `a.k <> 0 OR a.k > 100` trên `a`: dòng đó bị loại trước, nên không còn lỗi.

Biến một lỗi thành một kết quả cũng là đổi kết quả. Sửa: chỉ suy ra từ OR không thể lỗi, cùng quy tắc với §2.2.

## 3. Lần đo đầu: chậm hơn SQLite ở 9/10 câu

Khi 10 câu đã chạy và khớp SQLite, lần đo đầu (Windows, SF 0.01, qua giao thức PostgreSQL) cho thấy loopdb chậm hơn SQLite ở mọi câu trừ Q1. Các câu có join chậm hơn 2–14 lần (Q5 nặng nhất: 31,6 so với 2,3 ms), Q6 chậm hơn 3 lần, và Q19 chậm hơn 137 lần (§2.3 sửa câu này).

Chỉ có câu một bảng (Q1, Q6) chạy bằng executor vector của M6. Mọi câu có join chạy bằng executor từng dòng cũ, và executor đó đọc mọi dòng theo cách loopdb 22 §0 đã mô tả: decode **mọi** cột thành `Value`. Q12 quét `lineitem` (16 cột, 8 cột text, trong đó có `l_comment` dài 10–43 byte) để giữ khoảng 300 trên 60.000 dòng (ước lượng của planner). Mỗi dòng bị loại vẫn tốn 8 lần cấp phát `String`, rồi năm điều kiện được tính trên cây biểu thức từng dòng một.

## 4. Quét lá theo lô, và chỉ decode các cột được đọc

Phần tốn nhất của một câu join thường là **lần quét đầu**, tức bảng ngoài cùng của vòng lặp, và **phía dựng** của hash join hay merge join. Cả hai đều đọc một bảng đúng một lần, với điều kiện chỉ trên bảng đó. Đó chính là việc `vector::run` của M6 đã làm cho câu một bảng. Nên M7 tổng quát hóa nó thay vì viết code mới:

1. **`SelectPlan::decode`** ([plan.rs](../../loopdb/src/sql/plan.rs), `columns_read`): các cột của dòng ghép mà **bất kỳ** biểu thức nào đọc tới. Gồm điều kiện ON/WHERE của mọi bảng, biên của access path, khóa của hash/merge join, bộ lọc phía dựng, đầu ra, khóa sắp xếp, khóa GROUP BY và đối số của hàm gộp. Khi có gộp nhóm, đầu ra, HAVING và ORDER BY đọc dòng **sau** khi gộp (loopdb 22 §8 đã gặp lỗi này), nên không tính. Giá trị là `None` khi `SET enable_vectorized = off`: executor cũ y nguyên, làm chuẩn để so.
2. **`vector::scan`**: `run` của M6 cộng thêm offset. `Builder` ghi cột của bảng vào đúng vị trí trong dòng ghép (`src.offset + i`), nên điều kiện viết theo vị trí của dòng ghép chạy được trên lô. Lỗi thì vẫn như cũ: lô là tính toán thuần tới lúc giao cho consumer, nên gặp lỗi thì chạy lại lô đó từng dòng.
3. **Bảng đầu của join** ([exec.rs](../../loopdb/src/sql/exec.rs), `join_level` ở mức 0): `scan` với điều kiện của mức 0. Consumer `JoinRest` nhận từng dòng sống sót và gọi các mức sau, từng dòng như trước.
4. **Phía dựng của hash/merge join** (`read_once`): `scan` với `build_filter`. Consumer `Keep` lấy các cột của bảng đó.
5. **Các lần tra index của nested loop** (mỗi dòng ngoài vài dòng): vẫn từng dòng, nhưng chỉ decode các cột cần (`decode_columns`).

**Vì sao lỗi vẫn giống hệt.** Executor cũ, với mỗi dòng của bảng đầu: kiểm điều kiện mức 0, rồi chạy các mức sau, có thể lỗi ở đó. Cách mới kiểm điều kiện mức 0 cho 1.024 dòng trước, rồi mới chạy các mức sau. Xét hai trường hợp:
- **Điều kiện mức 0 lỗi ở dòng 10, mức sau lỗi ở dòng 5.** Executor cũ báo lỗi của dòng 5. Cách mới: tính lô gặp lỗi, nên chạy lại cả lô từng dòng từ dòng 0, và các mức sau chạy cho dòng 5 trước khi tới dòng 10. Vẫn là lỗi của dòng 5.
- **Điều kiện mức 0 qua hết.** Các mức sau chạy theo đúng thứ tự dòng, và lỗi đầu tiên là lỗi của executor cũ.

`LIMIT` cũng vậy: consumer trả `false` thì dừng, và phần điều kiện đã tính trước cho các dòng sau không có tác dụng gì nhìn thấy được.

EXPLAIN thêm dòng chân `Execution: batched scans of the first table and of hash/merge build sides (up to 1024 rows), joins row by row`.

Kết quả (Linux, SF 0.1, trong một process, trung vị 7 lần; cột giữa là executor cũ):

| câu | executor cũ | M7 | nhanh hơn | lần chạy thứ hai |
|---|---|---|---|---|
| Q1 (một bảng, M6) | 705,97 ms | 238,28 ms | 3,0× | 2,6× |
| Q3 | 187,28 ms | 123,93 ms | 1,5× | 1,3× |
| Q4 | 102,26 ms | 54,66 ms | 1,9× | 1,8× |
| Q5 | 244,23 ms | 211,30 ms | 1,16× | 1,17× |
| Q6 (một bảng, M6) | 472,28 ms | 207,71 ms | 2,3× | 2,2× |
| Q10 | 180,84 ms | 142,91 ms | 1,27× | 1,25× |
| Q12 | 472,61 ms | 329,53 ms | 1,43× | 1,32× |
| Q14 | 393,43 ms | 208,16 ms | 1,9× | 2,0× |
| Q19 | 22,78 ms | 31,27 ms | **0,73×** | 0,71× |
| Q21 | 147,83 ms | 132,38 ms | 1,12× | 1,0× |

Join nhanh lên **1,0–2,0 lần**, ít hơn câu một bảng (2,3–3×). Lý do: chỉ lần quét đầu chạy theo lô, còn các lần tra index và việc ghép dòng vẫn từng dòng.
- Q4 và Q14 được nhiều nhất: phần lớn thời gian là quét `orders` hoặc `lineitem` rồi loại gần hết.
- Q21 gần như không được gì: mọi bảng sau `nation` (25 dòng) đều đọc qua index, từng dòng.
- **Q19 chậm đi**: bảng quét theo lô là `part` (20.000 dòng ở SF 0.1) với một OR lớn gồm `IN` trên text. Engine vector chưa có vòng lặp có kiểu cho `IN` (loopdb 22 §3), nên mỗi phần tử của mỗi `IN` tạo một `Value` riêng, tức là tốn hơn executor cũ. Đây là lý do dễ thấy nhất, nhưng chưa đo bằng profiler. Bài tập cho loopdb 22 §3 là thêm `IN` có kiểu.

Lần đầu đo Q21 cho 178 ms (theo lô) so với 136 ms (từng dòng), tức chậm đi 30%. Kế hoạch là một. Chạy lại hai lần: 132 và 136 ms, tức không chậm đi. Chênh ±10–30% giữa các lần chạy là có thật trên máy này (WSL trên laptop). Vì vậy bảng có cột lần chạy thứ hai, và kết luận chỉ dựa trên những chênh lệch lớn hơn nhiễu.

## 5. So với SQLite

[tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py) nạp cùng các dòng vào SQLite (trong bộ nhớ, có `ANALYZE`, cùng index) và vào `loopdb-server` (qua giao thức PostgreSQL), chạy 10 câu cộng một bản Q19 nới rộng, và so từng dòng theo thứ tự. CI chạy nó ở SF 0.01. Thời gian của loopdb ở đây **gồm cả mạng** (localhost) và bộ nhớ đệm trang của server. Linux, SF 0.1, trung vị 5 lần:

| câu | loopdb (qua mạng) | SQLite | loopdb / SQLite |
|---|---|---|---|
| Q1 | 336,8 ms | 478,7 ms | 0,70 |
| Q3 | 146,5 ms | 89,2 ms | 1,6 |
| Q4 | 62,0 ms | 24,3 ms | 2,6 |
| Q5 | 209,6 ms | 293,8 ms | 0,71 |
| Q6 | 182,0 ms | 51,9 ms | 3,5 |
| Q10 | 125,8 ms | 123,9 ms | 1,0 |
| Q12 | 404,0 ms | 171,7 ms | 2,4 |
| Q14 | 221,2 ms | 797,9 ms | 0,28 |
| Q19 | 31,7 ms | 7,5 ms | 4,2 |
| Q21 | 160,9 ms | 63,9 ms | 2,5 |
| Q19 nới rộng | 122,4 ms | 47,6 ms | 2,6 |

**Bài học về bộ nhớ đệm.** Lần đo đầu ở SF 0.1 dùng server với bộ nhớ đệm mặc định 32 MiB. Các câu quét `lineitem` khi đó chậm hơn **3–5 lần** so với khi chạy trong một process, vì CSDL khoảng 150 MB không vừa bộ nhớ đệm: mỗi lần quét lại đọc file (qua page cache của hệ điều hành, kèm kiểm checksum mỗi trang). `loopdb-server --cache-mib` (như `shared_buffers` của PostgreSQL) sửa chuyện này. Con số trên dùng 1 GiB. Đây là lỗi benchmark phổ biến nhất: so một hệ thống "nóng" với một hệ thống "lạnh".

Đọc bảng:

- **loopdb thắng khi kế hoạch tốt hơn.** SQLite chỉ có nested loop, dùng index hoặc index tạm. Ở Q14, SQLite duyệt hết `part`, rồi với mỗi linh kiện tìm các dòng hàng qua index `lineitem_part` và chỉ sau đó mới lọc theo ngày. Tức là nó chạm tới mọi dòng của `lineitem` qua index, không theo thứ tự trên đĩa. loopdb quét `lineitem` một lần, giữ các dòng của tháng 9/1995, sắp xếp chúng rồi merge join với `part`, nhanh hơn 3,6 lần. (Theo `EXPLAIN QUERY PLAN`; nguyên nhân của con số chưa được đo riêng.) Ở Q1, gộp nhóm theo cột của M6 nhanh hơn B-tree tạm mà SQLite dùng cho GROUP BY. Ở Q5, SQLite đi từ `nation` qua bốn lần tra index. loopdb dùng hash join, và khi tắt hash join thì loopdb cũng mất 300 ms.
- **loopdb thua khi cùng kế hoạch, hoặc khi phải quét.** Q6 là một lần quét `lineitem` với bốn điều kiện: 208 ms so với 52 ms. Đây là chênh lệch của tầng lưu trữ. SQLite đọc bản ghi (header kiểu varint, giá trị liền nhau) ngay trên trang. loopdb thì, cho mỗi dòng, tìm khóa trong trang lá, đọc bitmap NULL, rồi chép các cột cần ra lô. Q19 có kế hoạch y hệt SQLite, và vẫn chậm hơn 4 lần vì cùng lý do cộng với chi phí mỗi lần tra index.
- **Ở các câu join còn lại**, khoảng cách 1,6–2,6 lần là chi phí của executor từng dòng (`Vec<Value>`, clone từng giá trị, cây biểu thức) trên các lần tra index, vốn không chạy theo lô.

## 6. So với các hệ thống khác

| | loopdb | PostgreSQL | SQLite | DuckDB |
|---|---|---|---|---|
| `(a∧b)∨(a∧c)` → `a∧(b∨c)` | có, chỉ khi OR không thể lỗi | có (`find_duplicate_ors`, `prepqual.c`) | không thấy trong kế hoạch; dùng từng nhánh làm một lần tra index (MULTI-INDEX OR) | có (`DistributivityRule`) |
| bộ lọc suy ra từ OR trên nhiều bảng | có | có (`extract_restriction_or_clauses`, từ 9.5) | hiệu quả tương tự nhờ MULTI-INDEX OR | có (filter pushdown) |
| join | từng dòng, lá theo lô | từng dòng (Volcano), JIT cho biểu thức | từng dòng (VDBE bytecode), chỉ nested loop + index, có Bloom filter | theo vector, hash join song song |
| lưu trữ | B+tree theo dòng | heap theo dòng | B-tree theo dòng | theo cột, nén |
| TPC-H | 10/22, dữ liệu riêng | 22/22 | 22/22 | 22/22, có `dbgen` tích hợp |

## 7. Giới hạn

- **10/22 câu.** Thiếu subquery tổng quát (§1.3).
- **Không phải dữ liệu `dbgen`**, nên không kiểm được bằng bộ đáp án chính thức của TPC.
- **Join vẫn chạy từng dòng.** Dòng ghép là `Vec<Value>`, và mỗi ứng viên của hash join được clone vào đó. Hash join theo lô (probe cả lô) là bài tập 1 của loopdb 22.
- **Scan vẫn là sàn.** `count(*)` trên một triệu dòng tốn 162 ms (loopdb 22 §6). SQLite đọc bản ghi của nó nhanh hơn loopdb decode dòng. Muốn đi xa hơn phải đổi định dạng lưu trữ.
- **Cost model chưa biết engine vector.** Hằng số chi phí mỗi dòng (loopdb 17) được đo cho executor cũ.

## 8. Kiểm chứng

- [tpch.rs](../../loopdb/tests/tpch.rs), SF 0.005 (30.000 dòng `lineitem`):
  - 10 câu, mỗi câu dưới 6 cấu hình (mặc định; tắt rewrites; tắt vector; chỉ nested loop; chỉ hash; thứ tự như viết). Cùng dòng, cùng thứ tự. Q19 bỏ cấu hình tắt rewrites (77 giây) và được kiểm bằng đáp án tự tính.
  - Đáp án tính thẳng trong Rust từ các dòng đã sinh cho Q1, Q6, Q12 và Q19. Ở SF này, Q19 chính thức không khớp dòng nào (kỳ vọng khoảng 0,1 dòng), nên có thêm một bản nới rộng (tiền tố brand, size lớn hơn, shipmode có thật), khớp hơn 5 dòng.
  - Kế hoạch: Q1/Q6 theo vector; Q19 bắt đầu từ `part` rồi dùng index `lineitem_part`, và khi tắt rewrites thì là nested loop không có hash join; Q4 là semi join; Q21 có cả semi và anti join; Q5 không bắt đầu từ `customer` như trong câu viết, mà có hash join.
- [sql.rs](../../loopdb/tests/sql.rs) `case_expressions`: NULL trong điều kiện, thiếu ELSE, simple CASE với NULL, nhánh không chọn thì không tính (`100 / x`), CASE trong và quanh hàm gộp, tham số, lỗi kiểu `42804`, lỗi cú pháp `42601`, gấp hằng số.
- [rewrites.rs](../../loopdb/tests/rewrites.rs) `common_parts_of_an_or_are_factored_out`: dạng Q19 với phép bằng viết ngược ở một nhánh, phép hút, OR không có phần chung, OR có phép chia (không tách, lỗi giữ nguyên), bộ lọc suy ra trên `c`. Bộ câu ngẫu nhiên `rewrites_never_change_results` có thêm ba dạng OR.
- [vectorized.rs](../../loopdb/tests/vectorized.rs) `joins_read_their_leaf_scans_in_batches`:
  - 11 câu cố định dưới 4 cách join: lỗi ở bảng đầu, AND và LIMIT dừng trước lỗi, lỗi ở mức sau đến trước lỗi của bảng đầu, lỗi trong bộ lọc phía dựng, các cột chỉ đầu ra/ORDER BY/GROUP BY/mức sau đọc, LEFT JOIN, EXISTS;
  - 200 câu ngẫu nhiên hai bảng, theo cả hai thứ tự, phải trùng executor cũ cả khi lỗi.
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): thêm `CASE` vào sinh điều kiện, thêm dạng Q19 (OR có điều kiện join chung, nhánh có điều kiện riêng từng bảng, `sum(CASE ...)`), và đếm các join có quét lá theo lô (CI đỏ nếu bằng 0). 20 seed: 4.568 câu khớp SQLite; 943 câu chạy bằng engine vector; 2.979 câu join có quét lá theo lô.
- [tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py) trong CI: 11 câu khớp SQLite ở SF 0.01.
- Mutation testing: 24 mutant trên `CASE` (parser, bind, chạy, gấp hằng), phép tách OR, bộ lọc suy ra, `never_fails`, `columns_read`, `decode_columns`, quét lá theo lô (`JoinRest`, `Keep`, offset của `Builder`, lô lỗi). Mỗi mutant chạy `tpch`, `vectorized`, `rewrites`, `sql`, `joins`, `join_order`, `subqueries` và 5 seed của `sqlite_diff.py`. Lần đầu bắt được **21/24**. Ba mutant sống:
  - "`CASE` không có WHEN vẫn được nhận": test chỉ thử `CASE ELSE 1 END`, mà câu này vẫn lỗi vì `ELSE` bị đọc như toán hạng. Thêm `CASE 1 END`.
  - "`a < b` coi như `b < a`": không OR nào có hai nhánh so sánh hai cột theo hai chiều. Thêm `(k < c_id AND ...) OR (c_id < k AND ...)`.
  - "conjunct nhiều bảng dùng như bộ lọc một bảng": **tương đương**. OR của bất kỳ tập con conjunct nào của mỗi nhánh vẫn được OR gốc kéo theo, và join order đặt điều kiện ở mức có đủ bảng của nó. Bộ lọc vẫn đúng, chỉ không còn là bộ lọc một bảng. Không test nào phân biệt được, vì kết quả không đổi.

  Sau đó: **23/24**, mutant còn lại là mutant tương đương.

## Câu hỏi tự kiểm tra

1. Vì sao `CASE x WHEN NULL THEN 1 ELSE 2 END` cho 2 cả khi `x` là NULL? Viết lại để nó cho 1 khi `x` là NULL.
2. Chứng minh `(a ∧ b) ∨ (a ∧ c) = a ∧ (b ∨ c)` trong logic ba giá trị khi `a` là NULL, xét mọi giá trị của `b`, `c`. Vì sao tính đúng đắn này không đủ để luôn được phép tách?
3. Bộ lọc suy ra ở §2.3 được **thêm** vào, còn OR gốc vẫn giữ. Nếu bỏ OR gốc đi (vì "đã có phần chung và bộ lọc rồi"), câu nào sẽ sai? Cho một dòng cụ thể của Q19.
4. Q19 ở SF 0.005 chạy 77 giây khi tắt rewrites. Ước lượng số phép tính điều kiện, rồi giải thích vì sao SQLite, không có phép tách, vẫn chỉ mất 0,3 ms.
5. Ở §4, điều kiện của bảng đầu được tính trước cho 1.024 dòng. Vì sao `LIMIT 5` vẫn không bao giờ báo lỗi của dòng thứ 100?
6. Vì sao benchmark với server dùng bộ nhớ đệm 32 MiB lại so không công bằng với SQLite trong bộ nhớ? Nêu một cách khác (không đổi bộ nhớ đệm) để so công bằng.

## Bài tập

1. **Scalar subquery tương quan (Q17, Q2).** Khử tương quan `WHERE l_quantity < (SELECT 0.2 * avg(l_quantity) FROM lineitem WHERE l_partkey = p_partkey)` thành một join với `GROUP BY l_partkey`. Chứng minh phép biến đổi đúng khi bảng con rỗng, tức khi `avg` là NULL.
2. **Subquery trong FROM (Q7, Q8, Q9, Q13).** Cho phép `FROM (SELECT ...) AS x`. Gợi ý: plan con được chạy một lần như một "bảng" tạm, rồi trở thành một `Source`.
3. **`count(DISTINCT x)` (Q16).** Mỗi nhóm giữ một tập hash. Làm cả cho engine vector, rồi đo Q16.
4. **Kiểu `DATE` và `NUMERIC`.** Thêm `DATE` (số ngày, in ra ISO) với `date + interval`, và `NUMERIC(p, s)` (số nguyên có số chữ số thập phân cố định). Chạy lại TPC-H với các câu gốc, không đổi kiểu.
5. **`dbgen` thật.** Nạp dữ liệu từ các file `.tbl` mà `dbgen` sinh ra (đọc file, tách bằng `|`), chạy ở SF 1, rồi so với bộ đáp án chính thức đi kèm spec.
