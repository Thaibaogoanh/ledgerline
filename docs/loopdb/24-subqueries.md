# loopdb 24: Subquery tổng quát, subquery trong FROM, WITH, và TPC-H 22/22

[Mục lục tài liệu](../README.md) · [loopdb 21: subquery thành semi-join và anti-join](21-subqueries.md) · [loopdb 23: TPC-H](23-tpch.md) · [loopdb 22: thực thi theo vector](22-vectorized.md)

Code:
- [subquery.rs](../../loopdb/src/sql/subquery.rs) (mới): `Env`, `Runtime`, `Runner`, bộ nhớ kết quả theo giá trị ngoài, `ValueSet` cho `IN`;
- [plan.rs](../../loopdb/src/sql/plan.rs): `BExpr::Outer`, `BExpr::Sub`, `SubPlan`, `Derived`; phạm vi tên nhiều tầng trong `Binder` (`Level`, `capture`, `resolve_outer`, `args`); `plan_query` (WITH, subquery trong FROM, giới hạn độ sâu); `flattenable`;
- [exec.rs](../../loopdb/src/sql/exec.rs), [vector.rs](../../loopdb/src/sql/vector.rs): `eval` của hai biến thể mới, `scan_raw` cho nguồn là subquery, `count(DISTINCT)`, `substr`;
- [parser.rs](../../loopdb/src/sql/parser.rs), [ast.rs](../../loopdb/src/sql/ast.rs): `WITH`, `(SELECT ...) AS x (cột, ...)`, `f(DISTINCT x)`;
- [explain.rs](../../loopdb/src/sql/explain.rs): các mục `SubPlan n`, `Subquery Scan`;
- [authz.rs](../../loopdb/src/sql/authz.rs): quyền trên bảng trong WITH và trong FROM;
- test [subqueries.rs](../../loopdb/tests/subqueries.rs), [tpch.rs](../../loopdb/tests/tpch.rs), [privileges.rs](../../loopdb/tests/privileges.rs), [fuzz.rs](../../loopdb/tests/fuzz.rs), [sql.rs](../../loopdb/tests/sql.rs), [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py), [tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py).

Milestone M8. M5b (loopdb 21) chỉ nhận một chỗ cho subquery: `EXISTS`/`IN` là một vế AND ở cấp cao nhất của `WHERE`, và chỉ khi nó viết được thành semi-join hay anti-join. Mọi chỗ khác báo `0A000`. Vì vậy 12 trong 22 câu TPC-H không chạy được (loopdb 23 §1.3). M8 cho subquery ở **mọi chỗ** một biểu thức được phép đứng, thêm subquery trong `FROM` và `WITH`. Kết quả: **cả 22 câu TPC-H** chạy và khớp SQLite từng dòng.

## 0. Cái gì mới

```sql
-- 1. Scalar subquery ở bất kỳ đâu: danh sách SELECT, WHERE, HAVING, ORDER BY,
--    trong CASE, trong hàm, trong một subquery khác.
SELECT p.id, (SELECT count(*) FROM q WHERE q.y = p.x) FROM p;
SELECT g FROM t GROUP BY g HAVING sum(v) * 200 > (SELECT sum(v) FROM t);

-- 2. IN / EXISTS không làm phẳng được: trong OR, trên GROUP BY, có LIMIT, ...
SELECT id FROM a WHERE a.g = 1 OR EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id);
SELECT id FROM a WHERE a.x IN (SELECT y FROM b GROUP BY y HAVING count(*) > 2);

-- 3. Tham chiếu ra ngoài ở độ sâu bất kỳ.
SELECT p.id FROM p WHERE EXISTS (
  SELECT 1 FROM q WHERE q.y = p.x AND EXISTS (
    SELECT 1 FROM r WHERE r.z = p.id AND r.w = q.y));

-- 4. Subquery trong FROM (derived table), có thể đặt tên cột.
SELECT d.g, d.n FROM (SELECT g, count(*) FROM a GROUP BY g) AS d (g, n) WHERE d.n > 3;

-- 5. WITH (common table expression), dùng được nhiều lần, nối nhau.
WITH r (k, t) AS (SELECT a_id, sum(y) FROM b GROUP BY a_id)
SELECT k FROM r WHERE t = (SELECT max(t) FROM r);
```

Thêm vào đó là hai hàm mà TPC-H cần: `count(DISTINCT x)` (Q16) và `substr(s, from[, count])` (Q7, Q8, Q9, Q22).

Các lỗi, theo mã của PostgreSQL:

| câu | lỗi |
|---|---|
| scalar subquery trả hơn 1 dòng (khi chạy) | `21000` |
| scalar hay `IN` subquery có hơn 1 cột | `42601` |
| `x IN (SELECT y ...)` với `x`, `y` khác kiểu | `42804` |
| subquery trong FROM không có alias | `42601` |
| danh sách cột dài hơn số cột của subquery | `42P10` |
| hai WITH cùng tên trong một mức | `42712` |
| `WITH RECURSIVE` | `0A000` |
| WITH tự tham chiếu (không RECURSIVE) | `42P01` |
| cột ngoài chưa gộp nhóm dùng trong subquery của câu có GROUP BY | `42803` |
| subquery trong `INSERT`/`UPDATE`/`DELETE` | `0A000` (chưa làm) |
| lồng quá 128 mức, hay quá 1.000 query trong một câu | `54001` |

## 1. Hai biến thể biểu thức mới

Cả M8 dựa trên hai biến thể của `BExpr`:

```rust
BExpr::Outer(k, ty)                // giá trị ngoài thứ k mà subquery này nhận
BExpr::Sub(Box<SubExpr { id, args, test, ty }>)   // SelectPlan.subplans[id]
```

Mỗi `SelectPlan` có thêm `subplans: Vec<SubPlan>`. Mỗi `SubPlan` là một plan đầy đủ (join, gộp nhóm, sắp xếp, LIMIT, và subplan riêng của nó), cộng với một `kind`:

| `SubKind` | giá trị của `BExpr::Sub` |
|---|---|
| `Scalar` | cột đầu của dòng duy nhất; không có dòng → NULL; hơn một → lỗi `21000` |
| `Exists` | `true` nếu có ít nhất một dòng |
| `In` | `test IN (các dòng)` theo logic ba giá trị |
| `Rows` | không phải giá trị: các dòng của một subquery trong FROM |

`args` là các biểu thức **trong câu ngoài** cho giá trị ngoài của subquery. Ví dụ với `(SELECT count(*) FROM q WHERE q.y = p.x)`, plan con có điều kiện `q.y = $o1` (`Outer(0)`), và `args = [p.x]` (cột của câu ngoài). Khi chạy, mỗi dòng ngoài tính `args` rồi chạy plan con với `outer = [giá trị của p.x]`.

Đây chính là SubPlan của PostgreSQL: `$o1` trong EXPLAIN của loopdb là `$1` trong EXPLAIN của PostgreSQL (PostgreSQL gọi là `PARAM_EXEC`).

## 2. Thực thi

### 2.1. `Env`: biểu thức đọc gì ngoài dòng của nó

Trước M8, `eval(expr, row, params)` nhận các tham số `$1, $2, ...`. Giờ nó nhận một `Env`:

```rust
pub struct Env<'a> {
    pub params: &'a [Value],     // $1, $2, ... của câu lệnh
    pub outer: &'a [Value],      // giá trị ngoài của query đang chạy
    pub run: &'a dyn Runtime,    // chạy các subplan của query này
}
```

`Env` deref ra `[Value]`, nên mọi chỗ cũ đọc `params[i]` vẫn chạy như trước. Các câu ghi (`INSERT`/`UPDATE`/`DELETE`) dùng `Env::plain(params)`, với `run = NoSubqueries` (báo `XX000` nếu bị gọi, tức là lỗi trong planner).

### 2.2. `Runner`: chạy và nhớ

`Runner` là `Runtime` của một plan:
- có một `Runner` con cho mỗi subplan (để chạy các subplan của subplan);
- có một bộ nhớ `HashMap<(id, khóa của args), kết quả>`.

Bộ nhớ là cái làm subquery tương quan rẻ. Nếu 30.000 dòng `lineitem` có 1.000 giá trị `l_partkey` khác nhau, subquery của Q17 chỉ chạy 1.000 lần chứ không phải 30.000. Subquery không tương quan có `args` rỗng, nên chỉ chạy **một lần** cho cả câu. Đó là InitPlan của PostgreSQL, không cần một loại plan riêng.

Bộ nhớ có giới hạn: quá 4.096 giá trị (`MEMO_LIMIT`) thì xóa hết rồi ghi lại từ đầu. Không có giới hạn này, một subquery tương quan trên bảng ngoài một triệu dòng giữ một triệu kết quả. Test `many_outer_values` chạy 6.000 giá trị ngoài (qua giới hạn) và so với cách viết bằng join.

Kết quả nhớ được cho mỗi loại:
- `Scalar`, `Exists`: một `Value`;
- `In`: một `ValueSet` (tập hash của khóa các dòng, có NULL hay không, rỗng hay không). Đây là "hashed SubPlan" của PostgreSQL. Mỗi lần tính `x IN (...)` chỉ là một lần tra hash;
- `Rows`: các dòng, **mã hóa như dòng của bảng** (§3.2).

### 2.3. Dừng sớm

Scalar subquery chỉ cần hai dòng đầu: dòng thứ hai đã là lỗi. EXISTS chỉ cần một dòng. Planner thêm `LIMIT 2` hay `LIMIT 1` vào plan con, trừ khi plan con là hàm gộp không có GROUP BY (luôn đúng một dòng). Nếu câu đã có LIMIT nhỏ hơn thì giữ nguyên LIMIT đó. Nhờ vậy `EXISTS (SELECT * FROM lineitem WHERE ...)` dừng ở dòng khớp đầu tiên, như semi-join.

### 2.4. `IN` và NULL

`x IN (các dòng)` là `x = y1 OR x = y2 OR ...` trong logic ba giá trị:

| | kết quả |
|---|---|
| không có dòng nào | FALSE (cả khi `x` là NULL) |
| `x` là NULL, có dòng | NULL |
| có dòng bằng `x` | TRUE |
| không dòng nào bằng, nhưng có dòng NULL | NULL (dòng NULL có thể là `x`) |
| còn lại | FALSE |

`NOT IN` là `NOT (x IN ...)`, nên NULL vẫn là NULL và dòng bị loại. Đây là cái bẫy nổi tiếng của `NOT IN` (loopdb 21 §4): `x NOT IN (SELECT a_id FROM b)` không trả dòng nào nếu `b.a_id` có một NULL. Bộ so sánh ngẫu nhiên với SQLite có dạng `NOT IN` trên cột có NULL, có GROUP BY (để không làm phẳng được), và chạy được qua `ValueSet`.

## 3. Phạm vi tên nhiều tầng

### 3.1. Tìm tên từ trong ra ngoài

M5b đã có phạm vi lồng nhau, nhưng chỉ trong **một** dòng ghép: subquery được làm phẳng thành một level join, và cột của nó nằm cùng dòng với cột của câu ngoài. Với subplan thì khác: plan con chạy riêng, có dòng riêng, và chỉ thấy câu ngoài qua `outer`.

`Binder` có thêm:
- `outer: Vec<Level>`: cột và phạm vi của các câu bao ngoài, gần nhất trước;
- `captures: Vec<(depth, col, ty)>`: các cột ngoài mà query này đã dùng.

Khi một tên không có trong query (`42703` hay `42P01`), binder tìm nó trong `outer[0]`, rồi `outer[1]`, v.v. Mức gần nhất có tên đó thắng, như trong chuẩn SQL. Lỗi khác (ví dụ `42702`, tên mơ hồ) dừng tìm kiếm ngay, không đi tiếp ra ngoài: nếu mức gần có hai cột `x`, đó là lỗi, dù mức xa có một `x` duy nhất.

Cột tìm thấy ở mức `d` thành `Outer(k)`, với `k` là vị trí của `(d, cột)` trong `captures` (dùng hai lần thì vẫn là một `k`).

### 3.2. Truyền qua các mức

Khi plan con xong, câu ngoài đổi `captures` của nó thành `args`:
- capture ở `depth = 1` là cột của chính câu ngoài → `BExpr::Col`;
- capture ở `depth = d > 1` là cột của một mức xa hơn → câu ngoài tự capture nó ở `depth = d − 1` → `BExpr::Outer`.

Vậy trong ví dụ 3 của §0, `p.id` ở mức trong cùng được truyền qua hai bậc:

```
mức 2 (r):  r.z = $o1 AND r.w = $o2          captures: (2, p.id), (1, q.y)
mức 1 (q):  q.y = $o1; args của subplan r = [$o2, q.y]
            captures: (1, p.x), (1, p.id)    ← p.id từ (2, p.id) của r
mức 0 (p):  args của subplan q = [p.x, p.id]
```

Mức 1 phải truyền `p.id` xuống dù chính nó không dùng. Mỗi plan con chỉ thấy `outer` của nó, không thấy gì xa hơn. Nhờ đó khóa nhớ `(id, args)` của §2.2 luôn đầy đủ: mọi giá trị ngoài mà kết quả phụ thuộc đều nằm trong `args`.

### 3.3. GROUP BY ở câu ngoài

Trong câu có GROUP BY, một subquery ở danh sách SELECT hay HAVING chạy **sau** khi gộp nhóm. Khi đó dòng ngoài là dòng của nhóm (cột nhóm, rồi giá trị các hàm gộp), không phải dòng đầu vào. Vì vậy `args` của nó phải là cột nhóm: `col_expr` tìm vị trí của cột trong `group_by`. Cột không có trong GROUP BY là lỗi `42803`, như khi dùng nó trực tiếp.

## 4. Subquery trong FROM và WITH

### 4.1. Nguồn là một subplan

`FROM (SELECT ...) AS d` được lập kế hoạch thành một `SubPlan` loại `Rows`, rồi trở thành một `Source` như một bảng:
- có một `TableDef` tạm: cột và kiểu lấy từ plan con, không có khóa, không có index, tên nội bộ duy nhất (`alias\0<số>`);
- `Source.derived = Some(Derived { id, args, rows })`.

Lúc chạy, `scan_raw` của một nguồn derived gọi `env.run.rows(id, args)` thay vì đọc B-tree. Các dòng đã được mã hóa như dòng của bảng, với mỗi giá trị được đổi sang kiểu khai báo của cột (mã hóa không lưu kiểu). Nhờ vậy mọi thứ đọc bảng (nested loop, hash join, merge join, engine vector, quét lá theo lô) đọc được nguồn derived mà không phải sửa. Subquery trong FROM tương quan với câu ngoài (khi chính câu chứa nó là subquery) cũng được nhớ theo `args`.

Thống kê cho cost model (loopdb 16–17): số dòng là số dòng plan con ước lượng, không có thống kê cột. Join order (loopdb 19) xử lý nó như mọi bảng.

### 4.2. WITH

Mỗi tên WITH được lưu (chưa lập kế hoạch) cùng với phạm vi của nó: các tên WITH thấy được ở chỗ định nghĩa, và số mức ngoài ở đó. Mỗi lần một `FROM` nhắc đến tên đó, thân WITH được lập kế hoạch như một subquery trong FROM.

Có một điểm tinh tế: **thân WITH phân giải tên ở chỗ nó được định nghĩa, không phải ở chỗ nó được dùng.**

```sql
SELECT a.id FROM a WHERE EXISTS (
  WITH w AS (SELECT b.y FROM b WHERE b.y = a.x)     -- a.x: câu ngoài cùng
  SELECT 1 FROM w, c WHERE c.id = w.y);
```

Nếu tên `w` được dùng sâu hơn nữa (trong một subquery của subquery), thân của nó vẫn phải thấy `a` ở đúng mức của `a`. Lần viết đầu lập kế hoạch thân WITH với danh sách `outer` của chỗ dùng, nên `a.x` được tìm ở sai mức. Test `names_resolve_in_the_nearest_query` có dạng này. Cách sửa: thân WITH nhận `outer[skip..]`, với `skip` là số mức nằm giữa chỗ định nghĩa và chỗ dùng, rồi cộng `skip` vào độ sâu các capture của nó.

WITH trong loopdb được **lập kế hoạch và chạy lại mỗi lần được nhắc đến**. Q15 nhắc `revenue` hai lần, nên quét `lineitem` hai lần (§7). PostgreSQL trước bản 12 luôn "materialize" (chạy một lần, giữ kết quả); từ bản 12, nó gộp thân WITH vào câu (inline) nếu tên chỉ dùng một lần, và materialize nếu dùng nhiều lần (có thể ép bằng `MATERIALIZED` / `NOT MATERIALIZED`). Làm materialize là bài tập 2.

### 4.3. Số query bị giới hạn

Mỗi lần nhắc tên WITH là một lần lập kế hoạch lại thân của nó. Thân đó lại có thể nhắc tên WITH trước nó hai lần:

```sql
WITH t0 AS (SELECT 1 AS x),
     t1 AS (SELECT a.x FROM t0 a, t0 b),
     t2 AS (SELECT a.x FROM t1 a, t1 b),
     ...
     t40 AS (SELECT a.x FROM t39 a, t39 b)
SELECT * FROM t40;
```

Câu ngắn này có 2^40 lần lập kế hoạch. Bộ đếm `PlanCount` đếm mọi query được lập kế hoạch trong một câu lệnh. Quá 1.000 (`MAX_QUERY_LEVELS`), hay lồng quá 128 mức (`MAX_QUERY_DEPTH`), thì báo `54001` ("statement is too complex"), như PostgreSQL báo khi hết `max_stack_depth`. Test trong [fuzz.rs](../../loopdb/tests/fuzz.rs):
- chuỗi 100 WITH nối nhau: chạy được;
- chuỗi 5.000: `54001`;
- 40 WITH, mỗi cái dùng cái trước hai lần: `54001`, dưới 10 giây;
- mọi dạng lồng ở độ sâu tối đa chạy trên stack 2 MiB (đo được: 1 MiB là đủ cho mọi dạng).

## 5. Khi nào vẫn làm phẳng

Subplan chạy đúng với mọi subquery, nhưng chỉ theo một chiều: duyệt câu ngoài, tra câu trong. Semi-join/anti-join của M5b để planner chọn hash hay merge join và thứ tự join. Nên M8 giữ phép làm phẳng khi được, và chỉ dùng subplan cho phần còn lại. Điều kiện (`flattenable`):
- `EXISTS`/`IN` là một vế AND cấp cao nhất của `WHERE`, và câu ngoài có `FROM`;
- subquery đọc đúng một bảng thật: không có join, không phải subquery trong FROM, không phải tên WITH, và bản thân nó không có WITH;
- không có `GROUP BY`, `HAVING`, `LIMIT`/`OFFSET`, hàm gộp.

Ví dụ trong TPC-H:
- Q4, Q21: `EXISTS`/`NOT EXISTS` → semi/anti join (như M7);
- Q16: `ps_suppkey NOT IN (SELECT s_suppkey FROM supplier WHERE ...)` → Hash Anti Join;
- Q18: `o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING ...)` → có GROUP BY, nên là subplan `IN` (một tập hash, tính một lần). Từ M9 (loopdb 25), `IN` không tương quan như vậy thành join với subquery đó;
- Q20: `s_suppkey IN (SELECT ps_suppkey FROM partsupp WHERE ...)` → Hash Semi Join, trong đó `partsupp` có bộ lọc chứa một subplan `IN` (không tương quan) và một subplan scalar tương quan.

## 6. EXPLAIN

```
Nested Loop  (cost=...)
  ...
  ->  Index Scan using partsupp_pkey on partsupp  (cond: ps_partkey = part.p_partkey)
        Filter: ... AND partsupp.ps_supplycost = (SubPlan 1)
Execution: ...
SubPlan 1 (scalar, correlated: $o1 = part.p_partkey)
  Aggregate  (cost=52.96..52.96 rows=1)
  ->  Nested Loop
        ->  Seq Scan on region
              Filter: region.r_name = 'EUROPE'
        ->  Index Scan using partsupp_pkey on partsupp  (cond: ps_partkey = $o1)
  ...
```

(Q2, rút gọn.) Mỗi subplan có một mục riêng, sau kế hoạch chính, thụt vào 2 dấu cách, ghi loại (`scalar`, `EXISTS`, `IN`, `FROM tên`) và các giá trị ngoài. Subplan được đánh số theo thứ tự gắn tên (WHERE trước danh sách SELECT), riêng cho mỗi plan. Nguồn derived in ra `Subquery Scan on d (SubPlan n)`.

Dòng `cond: ps_partkey = $o1` cho thấy điều quan trọng nhất: giá trị ngoài là một hằng số trong plan con, nên planner dùng được index trên nó. Một subquery tương quan có index trên cột tương quan là một lần tra B-tree cho mỗi giá trị ngoài khác nhau.

## 7. TPC-H 22/22

### 7.1. Các câu mới, và cách đổi

Cũng như loopdb 23 §1, câu truy vấn được đổi theo kiểu dữ liệu của loopdb (tiền bằng cent, ngày là text ISO). Thêm vào đó:

| câu | gốc | loopdb |
|---|---|---|
| Q7, Q8, Q9 | `extract(year FROM d)` | `substr(d, 1, 4)` (text) |
| Q22 | `substring(c_phone FROM 1 FOR 2)` | `substr(c_phone, 1, 2)` |
| Q17 | `l_quantity < (SELECT 0.2 * avg(l_quantity) ...)` | `l_quantity * 100 < (SELECT 20 * sum(l_quantity) / count(*) ...)` |
| Q20 | `ps_availqty > (SELECT 0.5 * sum(l_quantity) ...)` | `ps_availqty * 2 > (SELECT sum(l_quantity) ...)` (chính xác) |
| Q22 | `c_acctbal > (SELECT avg(c_acctbal) ...)` | `c_acctbal > (SELECT sum(c_acctbal) / count(*) ...)` (chính xác: `c_acctbal` là số nguyên và trung bình dương) |
| Q15 | `CREATE VIEW revenue0 ...` | `WITH revenue (...) AS (...)` |
| Q11 | `FRACTION = 0.0001 / SF` | `* 1000 >` (tức 0,001, giá trị ở SF 0.1, SF lớn nhất chạy ở đây), để HAVING giữ lại nhóm ở mọi SF (29 trên 3.529 ở SF 0.1) |
| Q13 | `AS c_orders (c_custkey, c_count)` | `count(o_orderkey) AS c_count` (SQLite không có danh sách cột cho subquery trong FROM) |
| Q18 | `sum(l_quantity) > 300` (spec: 312–315) | `> 250`: ở SF 0.005–0.01, không đơn nào quá 300 |
| Q8 | tỷ lệ (số thập phân) | `10000 * ... / sum(volume)` (phần vạn) |

Bộ sinh dữ liệu thêm "Customer ... Complaints" vào bình luận của một phần nhà cung cấp (spec §4.2.3 cho 5 trên 10.000; ở đây nhiều hơn, để SF nhỏ cũng có). Phần thêm không rút số ngẫu nhiên, nên các bảng khác giữ nguyên.

Ở SF 0.005, Q2, Q17, Q19 và Q20 gần như không khớp dòng nào (Q2 và Q20 rỗng, Q17 và Q19 ra NULL). Vì vậy `WIDENED` trong [tpch_data](../../loopdb/tests/tpch_data/mod.rs) có bản nới rộng của mỗi câu (tiền tố brand, khoảng size rộng hơn, cả vùng thay vì một nước). Test và `tpch_diff.py` chạy cả bản gốc lẫn bản nới rộng.

### 7.2. Kết quả

Đo trên Linux (WSL, không tải khác), SF 0.1 (600.050 dòng `lineitem`). Cột loopdb: trong một process, trung vị 5 lần ([examples/tpch.rs](../../loopdb/examples/tpch.rs) `bench`). Cột SQLite 3.45 (trong bộ nhớ): từ `tpch_diff.py --runs 5`. Hai lần chạy cả bộ lệch nhau khoảng ±10%, như ở loopdb 23 §4.

| câu | loopdb | SQLite | | câu | loopdb | SQLite |
|---|---|---|---|---|---|---|
| Q1 | 230 ms | 404 ms | | Q12 | 307 ms | 135 ms |
| Q2 | 11 ms | 5,0 ms | | Q13 | 447 ms | 137 ms |
| Q3 | 117 ms | 78 ms | | Q14 | 189 ms | 598 ms |
| Q4 | 66 ms | 23 ms | | Q15 | 320 ms | 579 ms |
| Q5 | 173 ms | 208 ms | | Q16 | 38 ms | 20 ms |
| Q6 | 160 ms | 51 ms | | Q17 | 7,9 ms | 10 ms |
| Q7 | 114 ms | 1.387 ms | | Q18 | 758 ms | 133 ms |
| Q8 | 41 ms | 26 ms | | Q19 | 26 ms | 6,2 ms |
| Q9 | 334 ms | 1.827 ms | | Q20 | 82 ms | 17 ms |
| Q10 | 102 ms | 122 ms | | Q21 | 116 ms | 56 ms |
| Q11 | 53 ms | 78 ms | | Q22 | 22 ms | 8,8 ms |

Tóm tắt:
- loopdb **nhanh hơn SQLite ở 9 câu**: Q1, Q5, Q7 (12×), Q9 (5,5×), Q10, Q11, Q14, Q15, Q17. Q7 và Q9 là join 6 bảng nằm trong subquery FROM. loopdb lập kế hoạch subquery đó như một câu riêng, với thứ tự join của M4 và hash join của M3. SQLite chỉ có nested loop (có index tạm); ở hai câu này nó chậm nhất bộ.
- **Chậm hơn 1,5–3×** ở Q2, Q3, Q4, Q6, Q8, Q12, Q13, Q16, Q21, Q22: phần lớn là scan và tra index từng dòng, như loopdb 23 §5.
- **Chậm nhất**: Q18 (5,7×), Q20 (4,8×), Q19 (4,2×). Q18 quét `lineitem` hai lần: một lần để dựng tập `IN` (gộp 150.000 nhóm), một lần cho merge join với `orders`. Một kế hoạch tốt hơn đi từ vài trăm đơn trong tập `IN` và tra `orders`, `lineitem` theo khóa. Muốn vậy, `IN` trên subquery có GROUP BY phải được làm phẳng thành join với subquery FROM, như PostgreSQL làm (bài tập 6). Đã làm ở [loopdb 25](25-in-subquery-joins.md): Q18 758 → 444 ms.

**SubPlan hay khử tương quan?** Ba câu có scalar subquery tương quan, chạy theo hai cách (cùng dòng, test kiểm):

| câu | SubPlan (loopdb M8) | khử tương quan bằng tay (join với GROUP BY) |
|---|---|---|
| Q2 | 11 ms | 84 ms |
| Q17 | 7,9 ms | 346 ms |
| Q20 | 82 ms | 356 ms |

Ở đây SubPlan thắng 4–44 lần. Lý do: câu ngoài đã được lọc chặt (Q17: 1 brand × 1 container, khoảng 20 part ở SF 0.1). Nên SubPlan chỉ chạy khoảng 20 lần, mỗi lần tra index `lineitem_part` khoảng 30 dòng. Bản khử tương quan thì gộp nhóm **cả** 600.000 dòng `lineitem` theo `l_partkey` để dùng 20 nhóm. Khi câu ngoài giữ nhiều dòng, chiều này đổi ngược. Đó là lý do khử tương quan phải là một lựa chọn theo chi phí, không phải một phép viết lại luôn làm (SQL Server chọn theo chi phí). Magic set (§8) lấy được cả hai: chỉ gộp nhóm các `l_partkey` mà câu ngoài cần.

### 7.3. Hai lỗi của cost model mà TPC-H tìm ra

Lần đo đầu, Q11 mất **1.084 ms** (SQLite 67 ms), Q22 110 ms. Cả hai lỗi đều có từ trước M8, nhưng chỉ lộ ra khi các câu này chạy được.

**1. Hash join và merge join chỉ tính các dòng khớp, không tính các ứng viên.** Kế hoạch của Q11:

```
Merge Join  (cond: nation.n_nationkey = supplier.s_nationkey)
  Join Filter: partsupp.ps_suppkey = supplier.s_suppkey
  ->  Nested Loop                         -- nation × partsupp: 80.000 dòng
  ->  Sort on supplier.s_nationkey
```

Khóa của merge join là `s_nationkey`, chỉ có một giá trị sau bộ lọc GERMANY. Vậy mỗi dòng `partsupp` có khoảng 40 ứng viên `supplier`, và mỗi ứng viên được chép vào dòng ghép rồi kiểm `ps_suppkey = s_suppkey`: 3,2 triệu lần. Cost model tính `r × MATCH_ROW` với `r` là số dòng **sau mọi điều kiện** (0,04 mỗi dòng ngoài), tức rẻ hơn thực tế khoảng 1.000 lần. Sửa: số ứng viên mỗi dòng ngoài được ước lượng chỉ từ điều kiện của khóa (cộng bộ lọc phía dựng), và `MATCH_ROW` cùng chi phí kiểm điều kiện tính trên số đó. Kế hoạch mới là hash join trên cả `ps_suppkey = s_suppkey` và `n_nationkey = s_nationkey`: **1.084 → 53 ms**, nhanh hơn SQLite.

**2. Semi/anti-join bằng nested loop bị tính như đọc hết phía trong.** `NOT EXISTS (SELECT * FROM orders WHERE o_custkey = c_custkey)` của Q22 được chạy bằng Hash Anti Join: dựng bảng băm trên cả 150.000 `orders`. Nested loop với index `orders_cust` dừng ở đơn đầu tiên của mỗi khách (loopdb 21 §5), nhưng cost model tính nó như đọc cả khoảng 10 đơn. Sửa: với `r` dòng khớp mỗi dòng ngoài, phần chạy của lần quét phía trong được tính `1/r` khi có khớp, và toàn bộ khi không (PostgreSQL chia như vậy trong `final_cost_nestloop`). **Q22: 110 → 22 ms.**

Mỗi lỗi có một test, và test đó đỏ khi bỏ phép sửa: kế hoạch của Q11 trong [tpch.rs](../../loopdb/tests/tpch.rs), và `nested_loop_semi_and_anti_joins_stop_at_the_first_match` trong [subqueries.rs](../../loopdb/tests/subqueries.rs) (2.000 khách, 20 đơn mỗi khách, có index).

## 8. So với các hệ thống khác

- **PostgreSQL**: cùng mô hình SubPlan / hashed SubPlan / InitPlan. Nó còn "kéo" (pull up) subquery trong FROM và `IN`/`EXISTS` vào câu ngoài thành join khi được, và từ bản 12 thì inline WITH. Nhưng nó **không** khử tương quan scalar subquery: Q17 và Q20 trên PostgreSQL vẫn là SubPlan chạy theo từng dòng, như ở loopdb. Đây là lý do Q17/Q20 chậm trên PostgreSQL ở SF lớn.
- **SQLite**: cũng chạy subquery tương quan theo từng dòng. Subquery trong FROM được gộp vào câu ngoài ("query flattening") khi được, còn không thì được materialize, có khi kèm một index tạm ("automatic index").
- **SQL Server, Oracle, DB2**: khử tương quan bằng các luật "Apply" (Galindo-Legaria và Joshi, *Orthogonal Optimization of Subqueries and Aggregation*, SIGMOD 2001): một scalar subquery tương quan trở thành một join với một gộp nhóm theo cột tương quan.
- **DuckDB, Umbra, HyPer**: khử tương quan **mọi** subquery (Neumann và Kemper, *Unnesting Arbitrary Queries*, BTW 2015). Nó tính câu trong một lần cho tập các giá trị ngoài khác nhau ("magic set"), rồi join lại. Không còn trường hợp phải chạy theo từng dòng.

loopdb đứng ở mức PostgreSQL: mọi subquery đều chạy đúng, cái đơn giản thì thành join, cái khác là SubPlan có nhớ kết quả. Bộ nhớ theo giá trị ngoài cho một phần lợi ích của magic set (mỗi giá trị khác nhau chỉ chạy một lần), nhưng vẫn là một lần chạy cho mỗi giá trị, không phải một lần cho tất cả.

## 9. Giới hạn

- **Không khử tương quan.** Scalar subquery tương quan chạy theo từng giá trị ngoài (bài tập 1).
- **WITH chạy lại mỗi lần được nhắc** (§4.2, bài tập 2).
- **Không có LATERAL**: subquery trong FROM không thấy các bảng khác trong cùng FROM.
- **Không có `WITH RECURSIVE`.**
- **Không có subquery trong `INSERT`/`UPDATE`/`DELETE`** (`0A000`).
- **Ước lượng thô.** Plan con không có thống kê cột; `Subquery Scan` có số dòng ước lượng của plan con. Bộ lọc trên nó được ước lượng bằng hằng số mặc định.
- **`count(DISTINCT)` không chia theo cột trong engine vector**: mỗi giá trị được thêm từng cái vào tập hash.

## 10. Kiểm chứng

- [subqueries.rs](../../loopdb/tests/subqueries.rs), 19 test. Mới trong M8:
  - `scalar_subqueries`: scalar ở danh sách SELECT, WHERE, HAVING, ORDER BY, trong CASE và hàm; không dòng → NULL; tương quan với câu có GROUP BY;
  - `run_subqueries_match_joins`: 40 điều kiện tương quan ngẫu nhiên trên bảng có NULL. Mỗi cái được viết thành 7 dạng không làm phẳng được (có LIMIT, trong OR, `count(*) > 0`, HAVING, trên subquery FROM, trên WITH, trong CASE), và phải cho cùng dòng với `EXISTS` được làm phẳng (semi-join của M5b). `IN`/`NOT IN` qua GROUP BY và LIMIT phải cho cùng tập TRUE, FALSE và NULL. `count(*)` tương quan phải bằng LEFT JOIN + GROUP BY;
  - `names_resolve_in_the_nearest_query`, `outer_names_through_subplans`: tên qua hai mức subplan, hai mức có cột cùng vị trí, mức gần thắng, mức gần mơ hồ (`42702`), thân WITH ở đúng mức, WITH trong che WITH ngoài;
  - `from_subqueries_and_with`, `from_subqueries_stop_at_limit`: danh sách cột, WITH dùng hai lần, nối nhau, che bảng; LIMIT trên subquery trong FROM dừng đúng chỗ (và lỗi ở dòng sau không xảy ra) với cả hai executor;
  - `aggregate_and_from_less_subqueries_are_not_joins`: hàm gộp và câu không FROM không bị làm phẳng; subquery không làm LEFT JOIN thành INNER; giá trị trong FROM nhận kiểu của cột;
  - `subquery_errors`: 21 câu lỗi với mã của bảng §0;
  - `explain_shows_subplans`, `many_outer_values` (qua `MEMO_LIMIT`), `nested_loop_semi_and_anti_joins_stop_at_the_first_match` (§7.3).
- [tpch.rs](../../loopdb/tests/tpch.rs), SF 0.005: 22 câu và 4 bản nới rộng, mỗi câu dưới 6 cấu hình, cùng dòng cùng thứ tự; đáp án tính trong Rust cho Q1, Q6, Q12, Q13, Q15, Q17 nới rộng và Q19; bản khử tương quan của Q2, Q17, Q20 cho cùng dòng với bản gốc (cả bản nới rộng); kế hoạch: Q2/Q17 có subplan tương quan đi qua index trên `$o1`, Q7/Q8/Q9/Q13/Q15/Q22 có `Subquery Scan`, Q16 là anti join, Q20 là semi join có subplan `IN` và subplan tương quan.
- [sql.rs](../../loopdb/tests/sql.rs) `count_distinct_and_substr`: NULL, theo nhóm, tập rỗng, hai executor, cột tên `distinct`, `sum(DISTINCT)` → `0A000`, `lower(DISTINCT ..)` → `42809`; `substr` với vị trí trước 1, sau cuối, độ dài 0, ký tự nhiều byte, NULL, độ dài âm (`22011`), kiểu tham số.
- [privileges.rs](../../loopdb/tests/privileges.rs): bảng trong thân WITH (cả WITH không được dùng) và trong subquery FROM cần quyền SELECT; tên WITH trùng tên bảng không cần quyền trên bảng đó.
- [fuzz.rs](../../loopdb/tests/fuzz.rs): mọi dạng lồng ở độ sâu tối đa chạy được trên stack 2 MiB; chuỗi WITH và WITH dùng hai lần bị chặn (§4.3).
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): 4 họ câu mới (scalar tương quan và không; IN/EXISTS trong OR, trên GROUP BY, `NOT IN` trên cột có NULL; subquery trong FROM với GROUP BY, JOIN, LEFT JOIN; WITH dùng lại và dạng Q15), thêm `count(DISTINCT)` và `substr`; đếm subplan theo loại, CI đỏ nếu một loại không chạy lần nào. 20 seed: **4.562 câu khớp SQLite**; subplan đã chạy: 209 scalar, 44 EXISTS, 99 IN, 412 FROM; vẫn 267 semi join và 311 anti join (làm phẳng).
- [tpch_diff.py](../../loopdb/tests/diff/tpch_diff.py) trong CI: **26 câu (22 + 4 nới rộng) khớp SQLite** ở SF 0.01.
- Mutation testing: 32 mutant trên `Runner` (số dòng scalar, EXISTS, `ValueSet`, khóa nhớ, `outer` của subplan, kiểu của dòng FROM), binder (capture, độ sâu, thứ tự tìm, tên mơ hồ, cột nhóm, số cột, kiểu IN, LIMIT thêm vào, `args`), WITH (dịch độ sâu, `outer[skip..]`, tên trùng, che tên), `flattenable`, `nullish`, quyền, `count(DISTINCT)`, `substr`. Mỗi mutant chạy `subqueries`, `sql`, `privileges`, `tpch`, `rewrites` và 5 seed của `sqlite_diff.py`. Lần đầu bắt được **20/32**. Trong 12 mutant sống, 10 là lỗ của test:
  - 5 mutant về tên ngoài (gộp capture hai mức, bỏ độ sâu, tìm từ xa vào gần, nhận tên mơ hồ, thân WITH thấy câu dùng nó): các test có sẵn đều là subquery **được làm phẳng**, nên tên được tìm trong một binder duy nhất và không đi qua `resolve_outer`. Test WITH có sẵn lại dùng cùng bảng `p` ở hai mức: phân giải sai mức + dịch độ sâu vẫn ra đúng cột. Lần sửa đầu của test đó vẫn sống sót vì đặt `x` ở cùng vị trí với `p.x`.
  - 5 mutant khác: WITH trong che WITH ngoài, hàm gộp bị làm phẳng, câu không FROM bị làm phẳng (test cũ chỉ có một dòng khớp nên không thấy dòng bị nhân), subquery bị coi là luôn NULL (LEFT JOIN thành INNER sai), giá trị FROM không đổi kiểu (tham số kiểu text nhận một số).
  - 2 mutant được thay bằng mutant khác: một mutant `substr` tương đương (`end.max(from)` chỉ khác khi độ dài âm, mà khi đó đã lỗi trước), và một mutant trên phép kiểm `Bounds::Empty` cho nguồn derived. Phép kiểm đó là code chết (nguồn derived không có index nên không có biên), nên đã bị xóa. Mutant thay nó ("quét FROM không dừng khi bên đọc dừng") lại sống sót: nó chỉ sai khi tắt engine vector, lúc LIMIT trên subquery FROM trả cả ba dòng. Có thêm test `from_subqueries_stop_at_limit` cho cả hai executor.

  Sau 3 test mới và các câu thêm vào test cũ: **32/32**. Hai phép sửa cost model ở §7.3 được kiểm theo cách tương tự (bỏ phép sửa thì test của nó đỏ).

## Câu hỏi tự kiểm tra

1. `SELECT id FROM a WHERE x NOT IN (SELECT y FROM b)`, với `b` có ba dòng `1`, `NULL`, `3`. Dòng `a` có `x = 2` có được trả không? Còn nếu `b` rỗng và `x` là NULL? Giải thích bằng bảng ở §2.4.
2. Vì sao planner thêm `LIMIT 2` (không phải `LIMIT 1`) vào một scalar subquery? Khi nào nó không thêm, và vì sao bỏ qua lúc đó vẫn đúng?
3. Trong ví dụ ở §3.2, mức 1 (`q`) không dùng `p.id`, nhưng vẫn phải capture nó. Nếu mức 2 đọc thẳng `p.id` từ `outer` của mức 0 thì bộ nhớ kết quả (§2.2) của subplan `r` sẽ sai thế nào? Cho một ví dụ hai dòng `p`.
4. Vì sao thân WITH phải phân giải tên ở chỗ định nghĩa? Viết một câu mà phân giải ở chỗ dùng cho kết quả khác (hay lỗi khác).
5. Q17 ở §7.2: SubPlan và bản khử tương quan, cái nào nhanh hơn, và vì sao câu trả lời đổi chiều khi `part` được lọc chặt hơn hay lỏng hơn? Ước lượng số dòng `lineitem` mỗi cách đọc.
6. Một câu có 40 WITH, mỗi cái dùng cái trước hai lần, bị từ chối dù chỉ dài vài trăm byte. Nếu WITH được materialize (chạy một lần, giữ kết quả), câu đó còn cần bị từ chối không? Giới hạn nào vẫn cần giữ?

## Bài tập

1. **Khử tương quan scalar subquery có gộp nhóm.** Viết phép biến đổi `x op (SELECT agg(..) FROM t WHERE t.k = outer.c AND ...)` → join với `(SELECT k, agg(..) FROM t WHERE ... GROUP BY k)`, như các câu trong `DECORRELATED`. Chứng minh nó đúng khi nhóm rỗng với `sum`/`min`/`max`, và chỉ ra vì sao nó **sai** với `count(*)` (gợi ý: `count` của nhóm rỗng là 0, không phải NULL; cần LEFT JOIN và `coalesce`). Sau đó dùng cost model để chọn giữa SubPlan và join (§7.2 cho thấy không cách nào luôn thắng).
2. **Materialize WITH.** Khi một tên WITH được nhắc hai lần trở lên và thân của nó không tương quan, chạy thân một lần, giữ các dòng trong `Runner`, và cho mọi `Subquery Scan` đọc chung. Đo lại Q15. Thêm `MATERIALIZED` / `NOT MATERIALIZED` như PostgreSQL 12.
3. **Magic set.** Cho subquery tương quan trên một cột: thay vì chạy một lần cho mỗi giá trị ngoài, gom các giá trị ngoài khác nhau của một lô (1.024 dòng của engine vector), chạy subquery **một lần** với `k IN (lô)` và `GROUP BY k`, rồi tra kết quả. Đây là bước đầu của Neumann–Kemper.
4. **LATERAL.** Cho `FROM a, LATERAL (SELECT ... WHERE b.k = a.k LIMIT 3) AS t`. Gợi ý: nguồn derived đã có `args`; chỉ cần cho `args` đọc cột của các nguồn trước nó trong cùng FROM, và chạy lại khi các cột đó đổi.
5. **Subquery trong DML.** Cho `UPDATE t SET x = (SELECT ...)` và `DELETE FROM t WHERE id IN (SELECT ...)`. Điều gì phải được kiểm lại: quyền (authz), snapshot (subquery đọc dữ liệu trước hay sau lệnh ghi?), và Halloween problem?
6. **`IN` trên subquery có GROUP BY thành join (Q18).** `o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING ...)`: cột `l_orderkey` là khóa nhóm, nên các dòng của subquery không trùng nhau, và `IN` tương đương với inner join với subquery đó trong FROM. Viết phép biến đổi này, rồi để join order (M4) đi từ tập nhỏ đó. Đo lại Q18. (Đã làm: [loopdb 25](25-in-subquery-joins.md).)
