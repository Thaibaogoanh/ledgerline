# loopdb 22: Thực thi theo vector

[Mục lục tài liệu](../README.md) · [loopdb 21: subquery](21-subqueries.md) · [loopdb 17: cost model](17-cost-model.md) · [loopdb 07: tầng SQL](07-sql-layer.md)

Code: [vector.rs](../../loopdb/src/sql/vector.rs) (cột, batch, decoder, evaluator, ba consumer), [exec.rs](../../loopdb/src/sql/exec.rs) (`execute_select` dùng chung consumer cho cả hai executor, `iterate_raw`), [btree.rs](../../loopdb/src/btree.rs) (`RangeIter::visit`), [plan.rs](../../loopdb/src/sql/plan.rs) (bước 9: chọn executor), [explain.rs](../../loopdb/src/sql/explain.rs) (dòng `Execution: vectorized`), công cụ đo [vector_bench.rs](../../loopdb/examples/vector_bench.rs), test [vectorized.rs](../../loopdb/tests/vectorized.rs) và [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py).

Milestone M6 của hướng query engine. M1–M5 làm planner chọn kế hoạch tốt hơn. M6 làm **chính executor** chạy một kế hoạch đã chọn nhanh hơn, mà không đổi kế hoạch.

## 0. Vì sao cần

Executor của loopdb (loopdb 07 §6) theo mô hình Volcano: mỗi dòng là một `Vec<Value>`, đi qua cây biểu thức bằng `eval`. Với `SELECT sum(price * discount) FROM lineitem WHERE shipdate >= 365 AND ...`, mỗi dòng phải:

- decode **mọi** cột thành `Value`, kể cả cột `comment` không ai đọc (một `String` mới mỗi dòng);
- đi qua cây biểu thức: mỗi nút là một `match` trên `BExpr`, một `match` trên `Value`, một lần clone giá trị cột, một `Result`;
- làm vậy cho mỗi điều kiện, mỗi biểu thức và mỗi hàm gộp.

Phép nhân thật chỉ là một lệnh CPU, còn phần quanh nó (dispatch, clone, cấp phát) là hàng chục đến hàng trăm. Đây là "interpretation overhead" mà bài báo MonetDB/X100 (Boncz, Zukowski, Nes, CIDR 2005) đo trên TPC-H Q1: một hệ thống thông dịch từng dòng dành phần lớn thời gian CPU cho việc gọi hàm, dispatch và chép dữ liệu, chỉ một phần nhỏ cho phép tính thật.

**Thực thi theo vector** là cách MonetDB/X100, rồi DuckDB, ClickHouse, Velox, Photon (Databricks) trả lời. Toán tử nhận và trả một **lô** khoảng 1.000 dòng, lưu **theo cột có kiểu** (`Vec<i64>`). Chi phí dispatch trả một lần cho mỗi lô chứ không phải mỗi dòng, và vòng lặp trong là một vòng `for` trên mảng số nguyên. Cách còn lại là **biên dịch** câu lệnh thành mã máy (HyPer, Umbra; PostgreSQL có JIT cho biểu thức từ bản 11). loopdb chọn vector vì không cần backend sinh mã, và vẫn giữ được executor cũ làm chuẩn so sánh.

Đo trên Linux (WSL) bằng [vector_bench.rs](../../loopdb/examples/vector_bench.rs): bảng 200.000 và 1.000.000 dòng hình dạng `lineitem` của TPC-H, mỗi câu chạy với `SET enable_vectorized = off` và `on`, trung vị 5 lần, hai kết quả được kiểm là giống nhau:

| câu | 200.000 dòng: từng dòng / vector | 1.000.000 dòng: từng dòng / vector |
|---|---|---|
| Q1: GROUP BY 2 khóa text, 8 hàm gộp | 286,00 / 102,76 ms (2,8×) | 1.478,73 / 520,72 ms (2,8×) |
| Q6: 4 điều kiện khoảng, `sum(price * discount)` | 190,86 / 57,51 ms (3,3×) | 701,73 / 203,63 ms (3,4×) |
| `count(*)`, không điều kiện | 123,09 / 18,56 ms (6,6×) | 550,28 / 162,51 ms (3,4×) |
| lọc + chiếu, 1% số dòng | 87,21 / 37,13 ms (2,3×) | 616,48 / 194,89 ms (3,2×) |
| GROUP BY số nguyên, 2.500 nhóm | 166,73 / 82,80 ms (2,0×) | 840,14 / 411,87 ms (2,0×) |
| `LIKE` trên text | 200,46 / 151,41 ms (1,3×) | 1.072,40 / 613,88 ms (1,7×) |
| `ORDER BY ... LIMIT 10` | 169,03 / 71,98 ms (2,3×) | 731,48 / 294,81 ms (2,5×) |

## 1. Phạm vi

Engine vector chạy câu **một bảng**: scan (toàn bảng hoặc theo khoảng index), WHERE, chiếu, GROUP BY, hàm gộp, rồi ORDER BY/LIMIT/OFFSET như cũ. Đây là dạng của TPC-H Q1 và Q6 (M7), và của phần lớn câu báo cáo trên một bảng sự kiện. `vector::supports` quyết định; planner đặt `SelectPlan.vectorized` ở bước 9, sau khi đã chọn kế hoạch, nên **kế hoạch không đổi**, chỉ executor đổi. EXPLAIN thêm một dòng chân:

```
Seq Scan on lineitem  (cost=0.00..17500.00 rows=1000000)
  Filter: lineitem.shipdate >= 365 AND ...
Execution: vectorized (batches of up to 1024 rows)
```

Câu có join vẫn chạy bằng executor cũ (bài tập 1). `SET enable_vectorized = off` (riêng loopdb, như `enable_rewrites`) tắt engine mới, để đo và để so kết quả.

## 2. Cột, batch và decoder

**Cột** (`Col`) có bốn dạng:

| dạng | lưu | dùng cho |
|---|---|---|
| `Int(Vec<i64>, Vec<bool>)` | giá trị và cờ NULL | `BIGINT`, kết quả số học |
| `Bool(Vec<bool>, Vec<bool>)` | giá trị và cờ NULL | `BOOLEAN`, kết quả so sánh |
| `Text(String, Vec<u32>, Vec<bool>)` | **một** buffer cho cả lô, vị trí kết thúc từng chuỗi, cờ NULL | `TEXT` |
| `Val(Vec<Value>)` | giá trị của executor cũ | kết quả trộn kiểu (hiếm) |

Ở chỗ cờ NULL là `NULL`, giá trị (`0`, `false`, chuỗi rỗng) chỉ để giữ chỗ. DuckDB dùng bitmap 1 bit thay vì `Vec<bool>` 1 byte (bài tập 3).

**Batch** là `n` dòng của một bảng, mỗi cột là `Option<Col>`: chỉ có các cột mà câu lệnh đọc (`needed_columns`). Đây là **chiếu sớm** (projection pushdown): cột `comment` của Q6 được kiểm UTF-8 (để lỗi dữ liệu hỏng vẫn là lỗi) nhưng không chép.

**Decoder** (`Builder::push`) đọc thẳng bytes của dòng (định dạng `encode_row`, loopdb 07 §3) vào các cột, không qua `Vec<Value>`. Chuỗi được nối vào buffer của lô, nên mỗi lô chỉ cấp phát một lần chứ không phải mỗi giá trị.

**Scan không chép.** Trước M6, iterator của B-tree (`RangeIter::next`) chép khóa và giá trị của mỗi entry ra hai `Vec<u8>` mới, và dựng lại `View` của trang cho mỗi entry. `RangeIter::visit` gọi `f(key, value)` với slice ngay trong trang (trang được giữ bằng `Arc` của cache), một `View` mỗi trang. Cả hai executor đều dùng nó. Với executor cũ, gần như không đổi gì vì chi phí của nó nằm ở chỗ khác. Với engine mới, `count(*)` trên 200.000 dòng giảm từ 72 xuống 30 ms (Windows), vì scan đã là phần lớn thời gian.

**Lô lớn dần**: 16, 32, 64… đến 1.024 dòng (`FIRST_BATCH`, `BATCH`). `LIMIT 10` chỉ đọc vài chục dòng chứ không phải một nghìn. 1.024 dòng × 8 byte là 8 KB một cột, vừa cache L1/L2; DuckDB chọn 2.048.

## 3. Biểu thức trên cả lô

`vector::eval` trả `V`: hoặc `S(Value)` (biểu thức không có cột, như `100 - 5` hay `$1`, tính một lần bằng chính `exec::eval`), hoặc `C(Col)` (một giá trị mỗi dòng; cột của batch được mượn, không chép).

- **Số nguyên** (`+ - * / %`, so sánh, đổi dấu) trên hai vế `Int` hoặc hằng số nguyên: vòng lặp có kiểu, `checked_add`… như `exec::binary`.
- **AND / OR / NOT** trên vế `Bool`: logic ba giá trị như `exec::eval`.
- **Text** so sánh với text (thứ tự byte, như `exec::compare`), **LIKE** trên text (gọi `exec::like` với `&str`, không chép chuỗi).
- **IS NULL** đọc thẳng cờ NULL.
- **Mọi thứ khác** (IN, hàm, CAST, nối chuỗi, kiểu trộn như `text = 5`): từng phần tử, gọi đúng hàm của executor cũ (`exec::binary`, `exec::eval` trên dòng dựng lại). Ngữ nghĩa giống nhau vì là cùng một hàm; chỉ chậm hơn.

Kết quả từng phần tử được gom lại thành cột có kiểu nếu có thể (`typed`), để toán tử tiếp theo dùng lại vòng lặp có kiểu.

**WHERE từng conjunct một.** Với mỗi conjunct, `passing` tính nó trên cả lô, rồi **nén** lô chỉ còn các dòng TRUE (`gather`). Conjunct sau và phần chiếu chỉ thấy các dòng đó. DuckDB giữ nguyên lô và chuyển một **selection vector** (danh sách vị trí còn sống); nén thì tốn một lần chép nhưng mọi vòng lặp sau đó liền mạch. Đây là đánh đổi có chủ ý (bài tập 2).

## 4. Đúng tuyệt đối: chạy lại lô khi có lỗi

Đây là phần khó nhất, và cũng là quyết định thiết kế chính của M6. Executor cũ xử lý **từng dòng đến cuối** rồi mới sang dòng sau, và AND dừng sớm theo từng dòng. Engine vector tính **từng biểu thức trên cả lô**. Ba ví dụ mà tính thẳng sẽ sai:

1. `WHERE x <> 0 AND 1000 / x > 10`. Executor cũ không bao giờ chia cho 0, vì AND dừng ở vế trái. Tính cả lô thì vế phải chạy cả ở dòng `x = 0`.
2. `SELECT 1000 / x FROM t LIMIT 8`, với `x = 0` ở dòng 9. Executor cũ dừng ở dòng 8, không lỗi. Lô 16 dòng đầu thì chứa dòng 9.
3. `SELECT big + id * 1000, 1000 / x FROM t`: dòng 1 tràn số (`22003`), dòng 50 chia cho 0 (`22012`). Executor cũ báo lỗi của dòng 1. Tính theo cột, cột thứ hai có thể lỗi trước.

Cách giải: **một lô là phép tính thuần cho tới khi được ghi nhận.** Mọi biểu thức của lô được tính trước. Chỉ khi tất cả thành công thì mới có tác dụng phụ (gửi dòng cho client, cập nhật trạng thái gộp). Nếu **bất cứ** thứ gì lỗi, lô đó được chạy lại **từng dòng**, theo thứ tự, bằng đúng logic của executor cũ (`Consumer::row`). Khi đó:

- lỗi được báo là lỗi executor cũ gặp đầu tiên;
- không có lỗi nào mà executor cũ không tới được, vì LIMIT, OFFSET và AND của từng dòng dừng trước;
- dòng mà OFFSET bỏ qua không bao giờ được chiếu: `Stream` bắt đầu chiếu sau chúng.

Lỗi là hiếm, nên đường chậm hầu như không chạy; nhưng khi chạy, nó cho **đúng** kết quả của executor cũ, không phải "gần đúng". Cũng vì vậy executor cũ vẫn ở lại: nó là định nghĩa của ngữ nghĩa.

Hai chỗ cần lập luận riêng:

- **Hàm gộp theo cột.** Gộp theo cột (hết `sum` thứ nhất trên cả lô, rồi `sum` thứ hai) đổi thứ tự cập nhật so với từng dòng. Chỉ `sum` có thể lỗi, và với đối số nguyên, lỗi duy nhất là tràn số, cùng một mã và một thông báo dù xảy ra ở đâu. Với đối số không phải số nguyên, `Aggregate` gộp theo thứ tự từng dòng. `sum` tràn ở **tổng chạy** (`MAX + 1 − 1`) vẫn được báo, vì cộng có kiểm từng dòng như executor cũ, không cộng bằng số rộng hơn rồi kiểm ở cuối.
- **Lỗi lúc lọc.** Nếu một conjunct lỗi, `run` chạy lại lô **như đã đọc**: từng dòng qua tất cả conjunct, rồi consumer, để LIMIT của consumer dừng được việc tìm lỗi.

## 5. Ba consumer, dùng chung cho hai executor

Phần sau WHERE là một `Consumer` với hai cửa:

- `row(&[Value])`: logic cũ của `execute_select`, chuyển nguyên vào đây;
- `batch(&Batch)`: bản theo lô, gọi `row` khi lô lỗi.

| consumer | làm gì | `batch` |
|---|---|---|
| `Stream` | gửi thẳng cho client (không gộp, không sort): OFFSET, LIMIT | chiếu cả lô, gửi từng dòng, dừng ở LIMIT |
| `Collect` | giữ mọi dòng cho sort | mặc định: từng dòng |
| `Aggregate` | GROUP BY và hàm gộp | khóa và đối số tính theo cột; nhóm tìm tại chỗ; `count`/`sum` theo cột |

Executor cũ gọi `c.row` cho mỗi dòng; engine vector gọi `c.batch`. Vì cùng một consumer, phần HAVING, ORDER BY, LIMIT sau khi gộp là **một** code cho cả hai.

**Tìm nhóm không dựng khóa.** Cách thẳng là dựng `Vec<Value>` cho mỗi dòng rồi tra `HashMap`: mỗi dòng một vector, mỗi khóa text một chuỗi mới. `Aggregate::group_of` băm khóa ngay trên các cột (`hash_key`), so khóa ngay trên các cột (`eq_key`), và chỉ dựng `Vec<Value>` khi gặp nhóm mới. Hàm băm (`hash_value`, `hash_text`) là của riêng engine, dùng cho cả hai phía, để một khóa băm từ cột và từ `Value` ra cùng một số. Riêng việc này đưa Q1 từ 300 xuống 235 ms (Windows, 200.000 dòng); thêm cột `Text` một buffer thì xuống 117 ms.

## 6. Kết quả và giới hạn

Đọc bảng §0:

- **Nhanh hơn 2–3,5 lần**, không phải 10 lần. Phần lớn thời gian còn lại là **scan**: đọc trang, giải mã độ dài từng trường, chép chuỗi. `count(*)` (không đọc cột nào) là sàn đó: 162 ms cho một triệu dòng. Q6 chỉ tốn thêm 40 ms trên sàn cho bốn điều kiện và một phép nhân, tức phần tính toán đã rẻ. Muốn nhanh hơn nữa phải đổi **định dạng lưu trữ** (lưu theo cột, như Parquet hay DuckDB), không phải executor. Đó là lý do các hệ OLAP vừa vector hóa vừa lưu theo cột: mỗi việc một nửa.
- **`count(*)` không tăng tuyến tính**: 18,6 ms cho 200.000 dòng, 162,5 ms cho một triệu (8,7×). Bảng một triệu dòng (khoảng 110 MB) không còn nằm trong cache CPU, và nhiều trang hơn phải qua bản đồ cache của loopdb. Con số này là của phần lưu trữ, không phải của executor.
- **LIKE** chỉ được 1,3–1,7×: `exec::like` đổi chuỗi và mẫu thành `Vec<char>` cho mỗi dòng, ở cả hai executor. Engine vector chỉ bỏ được phần clone chuỗi.
- **GROUP BY 2.500 nhóm** (2×): mỗi dòng vẫn băm và tra một bảng hash; bảng nhỏ nhưng truy cập ngẫu nhiên.
- Số đo trên Windows khi viết code (nhiễu hơn, cùng 200.000 dòng) cho 3–9×. Ở đây chỉ dùng số Linux.

Giới hạn:

- **Không có join theo vector.** Hash join theo lô (probe cả lô vào bảng hash) là bài tập 1, và là phần lớn công việc của Q3/Q5 ở M7.
- **Không SIMD tường minh.** Vòng lặp đi qua `Ints::at`, một `match` mỗi phần tử (cột hay hằng). Compiler không tự vector hóa được. Tách thành bốn vòng (cột-cột, cột-hằng, …) trên slice và bitmap NULL thì được (bài tập 3).
- **Nén thay cho selection vector** (§3).
- **Cost model không biết engine nào chạy**: chi phí một dòng (loopdb 17) vẫn là của executor cũ, nên planner có thể chọn index scan khi seq scan theo vector đã rẻ hơn (bài tập 4).
- `IN`, hàm, CAST chạy từng phần tử qua `exec::eval`.

## 7. So với các hệ thống khác

| | PostgreSQL | DuckDB | loopdb |
|---|---|---|---|
| mô hình | Volcano từng dòng; JIT (LLVM) cho biểu thức và decode khi câu đắt | vector, lô 2.048, push-based | vector cho câu một bảng, lô 16 → 1.024; Volcano cho phần còn lại |
| NULL | cờ trong tuple | bitmap mỗi vector | `Vec<bool>` mỗi cột |
| lọc | từng dòng | selection vector | nén lô |
| text | `varlena` mỗi giá trị | `string_t` 16 byte, chuỗi ngắn nằm tại chỗ | một buffer mỗi lô + offset |
| lỗi giữa lô | không áp dụng | lỗi ngay khi gặp | chạy lại lô từng dòng, đúng thứ tự của executor cũ |

## 8. Kiểm chứng

- [vectorized.rs](../../loopdb/tests/vectorized.rs), 7 test. Mọi câu chạy với `enable_vectorized` on và off, và phải cho cùng các dòng theo cùng thứ tự, hoặc cùng SQLSTATE:
  - **chọn executor**: câu một bảng có dòng chân, join và câu không FROM thì không, `SET ... = off` tắt nó;
  - **biên của lô**: 0, 1, 15, 16, 17, 47, 48, 49, 1.007–1.009, 2.031–2.033, 3.000 dòng (các lô 16, 32, … 1.024);
  - **lỗi**: AND dừng trước phép chia, LIMIT và OFFSET dừng trước dòng lỗi, lỗi đầu tiên theo thứ tự dòng khi hai cột lỗi ở hai dòng khác nhau, tràn ở tổng chạy, điều kiện không phải boolean, `-(-2⁶³)`;
  - **mọi loại biểu thức**: 28 câu (logic ba giá trị, IS NULL, LIKE, IN có NULL, BETWEEN, hàm, CAST, nối chuỗi, GROUP BY theo số, text, boolean, biểu thức, HAVING) và 4 câu có tham số;
  - **text**: chuỗi rỗng, ký tự nhiều byte (`日本語`, `Ä`), NULL, `LIKE` với `%` và `_` thoát, nhóm theo text và theo `a || b`, so sánh text với số;
  - **hàm gộp trên lô toàn NULL**: `sum`, `count`, `min`, `max` trên một đối số qua hàm (`abs(x)`, cột `Val`) là NULL ở mọi dòng của một lô (1.500 dòng NULL đầu bảng), có và không có GROUP BY;
  - **ngẫu nhiên**: 300 câu sinh từ một văn phạm (số học lồng nhau với `/` và `%`, so sánh, AND/OR/NOT, LIKE, IS NULL, GROUP BY, LIMIT/OFFSET), với dữ liệu có số 0, NULL và số gần `2⁶³`. Test kiểm rằng cả hai đường đều được thử: từ 10 đến 250 câu trong 300 phải lỗi.
- Bộ test cũ giờ chạy bằng engine vector, vì nó bật mặc định: mọi câu một bảng trong 165 test đi qua đường mới. Lỗi duy nhất tìm được theo cách này: khi có hàm gộp, danh sách chiếu, HAVING và ORDER BY đọc dòng **sau** khi gộp, nên không được dùng để chọn cột cần decode (`needed_columns`).
- [sqlite_diff.py](../../loopdb/tests/diff/sqlite_diff.py): `SET enable_vectorized` ngẫu nhiên, đếm câu chạy theo vector (dòng chân của EXPLAIN); `--require-all-joins` (CI) đỏ nếu không câu nào. 20 seed: 4.510 câu khớp SQLite, 975 câu chạy theo vector.
- [btree_model.rs](../../loopdb/tests/btree_model.rs): `visit` được so với `BTreeMap` trên mọi kiểu cận (gồm, loại trừ, không giới hạn), nửa số lần trên khóa có thật, và khi dừng giữa chừng.
- Mutation testing: 23 mutant trên `vector.rs` (OFFSET, lô lỗi bị bỏ, tràn số, logic ba giá trị, `<=`, NULL text, NOT LIKE, IS NOT NULL, WHERE bị bỏ, offset của chuỗi, băm và so khóa NULL, `sum` theo cột, `count(x)`, NULL trong `sum`, đổi dấu, cột không decode), công tắc trong `plan.rs` và `visit` trong `btree.rs`. Mỗi mutant chạy `vectorized`, `btree_model`, `sql`, `joins`, `join_order`, `rewrites`, `subqueries` và 5 seed của `sqlite_diff.py`. Lần đầu **22/23**. Thêm một lần chạy lại cho thấy thêm một mutant thật sự sống: lần đầu nó được tính là bị giết chỉ vì máy ngủ giữa lượt chạy.
  - "`sum` theo cột cho mọi kiểu" (bỏ điều kiện chỉ gộp theo cột khi đối số là số nguyên): không test nào có `sum` trên một lô mà đối số, qua một hàm, là NULL hết (cột `Val`, không phải `Int`). Thêm `aggregates_over_a_batch_of_nulls`.
  - "`visit` coi cận trên `Included` như `Excluded`": tầng SQL không bao giờ truyền cận `Included` (`bounds` đổi thành `Excluded(prefix_successor(..))`), và khóa ngẫu nhiên của `btree_model` hầu như không trùng khóa có thật. Thêm `visit` vào `btree_model` với cận lấy từ khóa có thật.

  Sau đó: **23/23**.

## Câu hỏi tự kiểm tra

1. Với `WHERE x <> 0 AND 1000 / x > 10`, engine vector tính `1000 / x` trên cả lô, kể cả dòng `x = 0`. Vì sao kết quả vẫn đúng? Nếu lô 1.024 dòng có một dòng `x = 0`, cái giá là gì?
2. Vì sao `Stream` phải bỏ các dòng của OFFSET **trước** khi chiếu? Cho một câu mà chiếu trước rồi bỏ sẽ cho kết quả khác executor cũ.
3. `Aggregate` cập nhật `sum` theo cột (hết hàm gộp này rồi tới hàm khác). Vì sao điều đó không đổi được lỗi mà người dùng thấy khi đối số là số nguyên? Khi nào nó sẽ đổi, và code tránh trường hợp đó thế nào?
4. Lô bắt đầu từ 16 dòng rồi gấp đôi. Nếu bắt đầu thẳng từ 1.024, kết quả có sai không? Cái gì tệ hơn?
5. Vì sao `count(*)` nhanh lên 3,4–6,6 lần, còn câu LIKE chỉ khoảng 1,3–1,7 lần?
6. Hàm băm của `Aggregate` là của riêng nó (`hash_value`), không phải `Hash` của `Value`. Vì sao? Điều gì xảy ra nếu băm một khóa text từ cột và từ `Value` ra hai số khác nhau?

## Bài tập

1. **Hash join theo vector.** Cho engine vector chạy câu hai bảng nối bằng hash join: dựng bảng hash từ bên trong như cũ, rồi probe **cả lô** bên ngoài, sinh lô kết quả (cặp vị trí ngoài/trong). Nhớ: lỗi giữa lô vẫn phải cho đúng lỗi của executor cũ.
2. **Selection vector.** Thay việc nén lô sau mỗi conjunct bằng một danh sách vị trí còn sống. Đo trên câu có bộ lọc giữ 90% dòng và câu giữ 1% dòng. Khi nào cách nào thắng?
3. **Bitmap NULL và vòng lặp không nhánh.** Đổi `Vec<bool>` thành bitmap `u64`, và tách `int_binary` thành vòng lặp riêng cho cột-cột, cột-hằng trên slice. Kiểm (bằng `cargo asm` hoặc `perf`) rằng compiler sinh lệnh SIMD cho phép cộng, và đo.
4. **Cost model biết engine.** Đo chi phí một dòng của seq scan và của biểu thức trong engine vector (như loopdb 17 đã đo cho executor cũ), rồi cho cost model dùng hằng số đó khi `enable_vectorized` bật. Tìm một câu mà planner đổi lựa chọn index scan → seq scan và nhanh hơn.
5. **Text ngắn tại chỗ.** Như `string_t` của DuckDB: chuỗi ≤ 12 byte nằm ngay trong phần tử 16 byte, chuỗi dài hơn giữ 4 byte đầu làm tiền tố để so sánh nhanh. So sánh với buffer + offset hiện tại trên Q1 (`returnflag`, `linestatus` một ký tự).
