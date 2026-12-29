# loopdb 16: Thống kê cho planner: ANALYZE, MCV, histogram và ước lượng số dòng

[Mục lục tài liệu](../README.md) · [loopdb 07: tầng SQL (planner, EXPLAIN)](07-sql-layer.md) · [loopdb 05: B+tree (giới hạn một cell)](05-btree.md) · [loopdb 13: phân quyền](13-privileges.md)

Code: [stats.rs](../../loopdb/src/sql/stats.rs) (thu thập, lưu, ước lượng), [explain.rs](../../loopdb/src/sql/explain.rs) (số dòng trên từng node), [catalog.rs](../../loopdb/src/sql/catalog.rs) (lưu theo chunk), [exec.rs `analyze`](../../loopdb/src/sql/exec.rs), [session.rs](../../loopdb/src/sql/session.rs), test [statistics.rs](../../loopdb/tests/statistics.rs).

Đây là bài đầu của hướng "query engine" ([ROADMAP](../../ROADMAP.md), milestone M1). Lộ trình: M1 thống kê → M2 cost model → M3 hash join và merge join → M4 chọn thứ tự join bằng quy hoạch động → M5 viết lại truy vấn → M6 thực thi theo vector → M7 một phần TPC-H.

## 0. Vì sao bắt đầu từ thống kê

Planner của loopdb trước bài này chọn đường đi bằng luật: có index khớp thì dùng, join theo đúng thứ tự viết trong `FROM`. Planner thật (PostgreSQL, SQL Server, Oracle) chọn bằng **chi phí**, và chi phí gần như tỉ lệ với **số dòng** đi qua mỗi bước. Hash join hay nested loop, bảng nào đi trước, có dùng index không: câu trả lời đúng đổi theo số dòng.

Vì vậy, trước cost model phải có ước lượng số dòng, và phải **đo** được ước lượng đó sai bao nhiêu. Nghiên cứu "How good are query optimizers, really?" (Leis và cộng sự, VLDB 2015) cho thấy trên benchmark JOB, sai số ước lượng số dòng gây ra phần lớn các plan tệ, nhiều hơn hẳn sai số của cost model. Nên bài này làm đúng một việc: ước lượng số dòng và hiển thị nó trong `EXPLAIN`. Lúc viết bài này planner chưa dùng ước lượng: kiểm được con số trước rồi mới để planner tin nó. Từ M2 ([loopdb 17](17-cost-model.md)) planner chọn đường truy cập theo chi phí tính từ chính các ước lượng này.

## 1. Dùng thế nào

```sql
ANALYZE t;        -- một bảng
ANALYZE;          -- mọi bảng bạn là chủ (superuser: mọi bảng)
ANALYSE t;        -- cách viết kiểu Anh, như PostgreSQL
EXPLAIN SELECT ...;   -- mỗi node có thêm (cost=S..T rows=N)
```

Output thật, trên bảng 20.000 dòng của test (`cat`: 40% là 0, còn lại đều trên 1..1000; `score`: tổng ba số đều 0..999; `tag`: 50 giá trị, 10% NULL):

```
EXPLAIN SELECT cat, count(*) FROM t WHERE score BETWEEN 1400 AND 1600 AND tag IS NOT NULL
GROUP BY cat ORDER BY cat LIMIT 20;

-- chưa ANALYZE: đoán mặc định
Limit  (cost=1404.29..1404.29 rows=5)
->  Sort  (key: t.cat)  (cost=1404.29..1404.29 rows=5)
      ->  HashAggregate  (group: t.cat)  (cost=1401.99..1401.99 rows=5)
            ->  Seq Scan on t  (cost=0.00..1400.00 rows=5)
                  Filter: t.score >= 1400 AND t.score <= 1600 AND t.tag IS NOT NULL

-- sau ANALYZE t
Limit  (cost=31078.50..31078.50 rows=20)
->  Sort  (key: t.cat)  (cost=31078.50..31078.50 rows=1001)
      ->  HashAggregate  (group: t.cat)  (cost=29083.06..29083.06 rows=1001)
            ->  Seq Scan on t  (cost=0.00..28000.00 rows=2708)
                  Filter: t.score >= 1400 AND t.score <= 1600 AND t.tag IS NOT NULL
```

Số thật (test in ra): bộ lọc giữ **2.742** dòng, chia thành **818** nhóm.

- Trước `ANALYZE`, scan lệch 548 lần (5 so với 2.742).
- Sau `ANALYZE`, scan lệch 1,2% (2.708).
- Số nhóm lệch 1,22 lần (1.001 so với 818). Bộ ước lượng giả định mọi giá trị của `cat` đều còn sau bộ lọc. Trong thực tế, khi bộ lọc chỉ giữ 14% số dòng, các giá trị hiếm (khoảng 12 dòng mỗi giá trị) có xác suất mất hết. PostgreSQL có công thức sửa cho việc này (bài tập 6).

## 2. Thu thập những gì

Giống `pg_statistic` của PostgreSQL, bỏ bớt:

| Mức | Thống kê | Cách có |
|---|---|---|
| Bảng | `rows`: số dòng | Đếm chính xác trên mọi dòng |
| Cột | `null_frac`: tỉ lệ NULL | Đếm chính xác trên mọi dòng |
| Cột | `ndv`: số giá trị khác nhau (không tính NULL) | Ước lượng từ mẫu (§4) |
| Cột | `mcv`: tối đa 100 giá trị phổ biến nhất, kèm tỉ lệ dòng của mỗi giá trị | Từ mẫu |
| Cột | `histogram`: tối đa 101 cận, chia các giá trị **không phải MCV** thành tối đa 100 bucket có số dòng bằng nhau | Từ mẫu |

Với cột `cat` ở trên: `null_frac = 0`, `ndv` là số giá trị khác nhau đếm đúng (mẫu là cả bảng), MCV đứng đầu là `(0, 0,396)`, và histogram có 101 cận trên các giá trị còn lại trong 1..1000.

`STATS_TARGET = 100` lấy theo `default_statistics_target` của PostgreSQL.

## 3. Lấy mẫu: đọc hết, giữ một ít

`ANALYZE` quét toàn bảng một lần ([`exec::analyze`](../../loopdb/src/sql/exec.rs)). Mỗi dòng đi vào `Collector`:

- `rows` và số NULL của từng cột được đếm trên **mọi** dòng. Phần này rẻ nên đếm cho chính xác.
- Dòng được đưa vào một mẫu tối đa `SAMPLE_ROWS = 30.000` dòng bằng **reservoir sampling** (Algorithm R của Vitter). Dòng thứ k (đếm từ 1) thay một ô ngẫu nhiên trong mẫu với xác suất `30000/k`.

Vì sao mọi dòng có cùng cơ hội nằm trong mẫu: quy nạp. Giả sử sau k−1 dòng, mỗi dòng nằm trong mẫu với xác suất `S/(k−1)`. Dòng k vào với xác suất `S/k`. Một dòng cũ bị đẩy ra khi dòng k vào *và* chọn đúng ô của nó: `S/k · 1/S = 1/k`. Vậy dòng cũ còn lại với xác suất `S/(k−1) · (1 − 1/k) = S/k`. Mọi dòng đều `S/k`.

Bộ nhớ là O(30.000 dòng) dù bảng lớn bao nhiêu. Không có Algorithm R thì phải biết trước số dòng (để chọn ngẫu nhiên) hoặc giữ cả bảng.

Vì sao 30.000: PostgreSQL dùng `300 × statistics_target`. Lý do là kết quả của Chaudhuri, Motwani, Narasayya ("Random sampling for histogram construction", SIGMOD 1998): với kích thước mẫu cỡ đó, cận của histogram sai lệch ít với xác suất cao, và kích thước mẫu cần **không phụ thuộc vào số dòng của bảng**. Test chứng minh điều này: bảng 60.000 dòng chỉ lấy mẫu 30.000, mà ước lượng vẫn có trung vị q-error là 1,00 (§9).

Hạt giống ngẫu nhiên là số trang gốc của bảng. Cùng dữ liệu cho cùng thống kê, nên plan không đổi giữa hai lần `ANALYZE` chỉ vì may rủi. PostgreSQL thì không làm vậy: mỗi lần `ANALYZE` lấy mẫu khác.

Test `a_sampled_table_is_estimated_well_too` có cột `id` tăng theo thứ tự chèn, và kiểm `id >= 45000`. Nếu mẫu chỉ là 30.000 dòng đầu, histogram nằm hết dưới 30.000 và ước lượng gần 0. Một mutant làm đúng điều đó bị bắt ở đây.

## 4. Đếm số giá trị khác nhau từ một mẫu

Đây là phần khó nhất. Mẫu có `n` dòng và `d` giá trị khác nhau. Bảng có `N` dòng. Có bao nhiêu giá trị khác nhau trong bảng?

- Chỉ lấy `d` thì luôn thiếu: các giá trị hiếm phần lớn không lọt vào mẫu.
- Nhân `d · N/n` thì luôn thừa: giá trị phổ biến xuất hiện ở mọi phần của bảng, không nhân lên được.

loopdb dùng ước lượng "Duj1" của Haas và Stokes (1998), cũng là thứ PostgreSQL dùng:

```
ndv = n·d / (n − f1 + f1·n/N)
```

với `f1` là số giá trị chỉ xuất hiện **đúng một lần** trong mẫu. Ý tưởng: `f1` lớn nghĩa là còn nhiều giá trị hiếm chưa thấy, nên ước lượng tăng về phía `N`. `f1 = 0` (mọi giá trị đều thấy ít nhất hai lần) thì công thức cho đúng `d`.

Hai trường hợp đáng xem:

- Mẫu là cả bảng (`N ≤ 30.000`): `ndv = d`, chính xác.
- Mọi giá trị trong mẫu đều xuất hiện một lần (`f1 = d = n`): gần như chắc chắn cột là duy nhất (khóa, id). Thay vào công thức: `n·d / (0 + n·n/N) = N`. Công thức tự cho đúng số dòng, không cần nhánh riêng. Bản đầu của code có một nhánh riêng cho trường hợp này. Mutation testing cho thấy xóa nhánh đó không đổi gì, nên đã xóa. PostgreSQL lưu `stadistinct = −1` cho trường hợp này, nghĩa là "bằng số dòng", để con số tăng theo bảng mà không cần `ANALYZE` lại.

Test `distinct_counts_from_a_sample`: cột có 5.000 giá trị, mỗi giá trị 20 lần (100.000 dòng), mẫu 10.000 dòng. Mỗi giá trị lọt vào mẫu với xác suất `1 − 0,9²⁰ ≈ 0,88`, nên mẫu thấy khoảng 4.390 giá trị. Duj1 sửa lên khoảng 5.000, và test đòi kết quả trong [4700, 5300]. Bản đầu của test chấp nhận [4000, 6000], rộng tới mức thay Duj1 bằng `d` vẫn qua. Mutation testing bắt được lỗ hổng đó. Cột duy nhất phải cho đúng 100.000.

## 5. Vì sao vừa MCV vừa histogram

Histogram equi-depth (các bucket có số dòng bằng nhau) mô tả tốt phân bố "mượt". Nhưng nếu 40% dòng có `cat = 0`, giá trị 0 chiếm 40 bucket liền nhau có cận đều là 0. Khi đó histogram mất độ phân giải cho phần còn lại, và `cat = 0` lẫn `cat = 1` đều khó ước lượng.

Nên làm hai bước:

1. Kéo các giá trị **phổ biến hơn hẳn trung bình** ra danh sách MCV, kèm tỉ lệ chính xác của từng giá trị. Luật của PostgreSQL: số lần xuất hiện trong mẫu phải ít nhất 1,25 × trung bình và ít nhất 2. Riêng trường hợp mẫu thấy mọi giá trị và chúng vừa trong 100 ô, giữ tất cả: khi đó MCV mô tả cột chính xác hoàn toàn.
2. Histogram chỉ dựng trên phần còn lại. Cận thứ k là giá trị ở vị trí `k/buckets` của các giá trị còn lại đã sắp xếp.

Equi-depth thay vì equi-width (bucket cùng độ rộng) vì sai số của equi-depth có tràn: mỗi bucket chứa khoảng 1% số dòng, nên ước lượng trong một bucket sai không quá khoảng 1% bảng, dù dữ liệu lệch đến đâu. Equi-width trên dữ liệu lệch có thể có một bucket chứa 90% số dòng.

## 6. Từ điều kiện ra tỉ lệ

[`Estimator`](../../loopdb/src/sql/stats.rs) biến mỗi điều kiện thành **selectivity**: tỉ lệ dòng thỏa điều kiện. Số dòng là `rows × selectivity`.

| Điều kiện | Công thức |
|---|---|
| `x = c`, c là MCV | tỉ lệ của c trong MCV |
| `x = c`, c không là MCV | `(1 − null_frac − tổng MCV) / (ndv − số MCV)`: phần còn lại chia đều cho các giá trị còn lại |
| `x = NULL` | 0 (không bao giờ đúng) |
| `x = $1`, `x = cột khác cùng bảng` | `(1 − null_frac) / ndv`: giá trị trung bình |
| `x < c` | MCV thỏa điều kiện + phần histogram dưới c × (1 − null_frac − tổng MCV) |
| Vị trí trong một bucket | nội suy tuyến tính giữa hai cận. Text đổi 8 byte đầu thành số big-endian (thứ tự số trùng thứ tự byte của chuỗi) |
| `x > a AND x < b` cùng cột | `P(x > a) + P(x < b) − (1 − null_frac)`, **không** nhân hai tỉ lệ |
| `x IS NULL` | `null_frac` |
| `x IN (a, b, c)` | tổng của từng `x = …`, tối đa 1 |
| `x <> c` | `1 − P(x = c) − null_frac` |
| `NOT p` | `1 − P(p)` |
| `p OR q` | `P(p) + P(q) − P(p)·P(q)` |
| `p AND q` | `P(p)·P(q)` (giả định độc lập) |
| `x LIKE …` | 0,005 (chưa phân tích pattern) |
| `a.x = b.y` (join) | `(1 − nf_a)(1 − nf_b) / max(ndv_a, ndv_b)` |

Hai chỗ đáng nhớ:

**Khoảng không phải hai bộ lọc độc lập.** Với `score >= 1000 AND score < 2000`, nhân hai tỉ lệ cho `0,67 × 0,67 ≈ 0,45`. Sự thật là 0,67: hai điều kiện trên cùng một cột phụ thuộc hoàn toàn vào nhau. PostgreSQL (`clauselist_selectivity`) ghép cặp cận dưới và cận trên của cùng một cột. loopdb làm giống vậy. Khi không có thống kê, cặp đó nhận mặc định 0,005 thay vì `(1/3)² = 0,11`. Nếu khoảng rỗng (`x > 6000 AND x < 5000`) và các cận đọc được từ histogram, kết quả gần 0. PostgreSQL lúc đó vẫn cho 0,005.

**Join dùng `max(ndv)`.** Đây là giả định "containment" từ System R: mỗi giá trị của phía có ít giá trị khác nhau đều có mặt ở phía kia. Bảng `b` 20.000 dòng có `a_id` thuộc 1000 giá trị, bảng `a` 1000 dòng: `1000 × 20000 / 1000 = 20000`, đúng bằng số dòng join thật.

### Khi chưa ANALYZE

Dùng đúng các con số mặc định của PostgreSQL (`utils/selfuncs.h`): `=` là 0,005; `<`, `>` là 1/3; khoảng là 0,005; `LIKE` là 0,005; 200 giá trị khác nhau. Bảng chưa analyze được coi như có 1000 dòng. PostgreSQL thì suy số dòng từ kích thước file của bảng, còn loopdb chưa theo dõi kích thước đó.

## 7. Số dòng trên từng node của EXPLAIN

[explain.rs](../../loopdb/src/sql/explain.rs) tính từ dưới lên:

- **Scan**: `rows(bảng) × selectivity(mọi điều kiện ở mức đó)`. "Mọi điều kiện" gồm cả điều kiện của index scan (`id = 5`, `entry_id >= 100`), viết lại thành biểu thức trên dòng ghép.
- **Tra cứu duy nhất** (đủ cột khóa chính hoặc đủ cột của một unique index với `=`): tối đa 1 dòng, bất kể thống kê nói gì.
- **Nested Loop**: `rows(phía ngoài) × rows mỗi lần quét phía trong`. Dòng scan phía trong hiển thị số dòng **mỗi vòng**, như PostgreSQL. `LEFT JOIN` ít nhất bằng số dòng phía ngoài.
- **HashAggregate**: tích `ndv` của các cột group (cộng 1 nếu cột có NULL, vì NULL là một nhóm), không vượt số dòng đầu vào. Không có `GROUP BY` thì là 1.
- **Limit**: `min(n, rows − offset)`. Với `LIMIT $1` thì lấy 10% số dòng, như PostgreSQL.
- Mọi số được làm tròn và ít nhất là 1, như `clamp_row_est` của PostgreSQL. Ước lượng bằng 0 sẽ làm mọi plan phía trên trông như không tốn gì.

**Lỗi mà test tìm ra.** Lần chạy đầu, `SELECT * FROM b JOIN a ON a.id = b.a_id` ước lượng 20 dòng thay vì 20.000. Planner biến `a.id = b.a_id` thành điều kiện của index scan, nhưng vẫn giữ nó trong danh sách filter (executor kiểm lại, vô hại). Bộ ước lượng đếm điều kiện đó hai lần: `1/1000 × 1/1000`. Sửa: một filter trùng với điều kiện của access path (kể cả khi viết ngược hai vế) chỉ được tính một lần. PostgreSQL tránh lỗi này theo cách khác: nó tách điều kiện index khỏi filter ngay khi lập plan.

**Lỗi cũ mà bài này lộ ra.** `ORDER BY cat` sau `GROUP BY` hiển thị là `Sort (key: t.id)`. Sau khi group, khóa sort trỏ vào dòng đã gộp (các cột group, rồi một cột cho mỗi aggregate), nhưng `EXPLAIN` lại đặt tên theo dòng gốc. Lỗi này có từ trước, nhưng chỉ thấy khi in plan cạnh số dòng. Đã sửa, và có test.

## 8. Lưu ở đâu

Trong catalog, cùng giao dịch với dữ liệu, như mọi thứ khác của catalog ([loopdb 07 §1](07-sql-layer.md)). Hệ quả:

- `BEGIN; ANALYZE t; ROLLBACK` không để lại gì. Trong giao dịch, `EXPLAIN` thấy thống kê vừa thu.
- Thống kê là ảnh chụp. Chèn thêm dòng không đổi thống kê cho tới lần `ANALYZE` sau (test kiểm điều này).
- `DROP TABLE` xóa thống kê cùng bảng, như xóa grant ([loopdb 13](13-privileges.md)). Nếu không, một bảng mới cùng tên sẽ được lập plan theo số dòng của bảng cũ.

**Chia chunk.** Một cell B+tree tối đa khoảng 2 KiB (`MAX_CELL`, [loopdb 05](05-btree.md)). Thống kê của một cột với 100 MCV và 101 cận đã vượt mức đó. Nên thống kê được mã hóa thành một chuỗi byte rồi cắt thành chunk 1 KiB:

```
"s" 0x00 <độ dài tên u16> <tên bảng> <số chunk u16 big-endian>
```

- Số chunk dạng big-endian để các chunk xếp đúng thứ tự trong B+tree, đọc bằng một range scan.
- Độ dài tên đứng trước tên bảng, như khóa grant: range của bảng `t` không bao giờ lấn sang chunk của bảng `tt`.
- `ANALYZE` lần sau xóa hết chunk cũ trước khi ghi. Giải mã từ chối byte thừa. Nếu chunk của hai lần chạy bị trộn (chẳng hạn lần sau ngắn hơn mà quên xóa), lệnh báo lỗi `XX001` thay vì lập plan bằng nửa này nửa kia.
- Thống kê có số cột khác bảng hiện tại thì bị bỏ qua, không báo lỗi.

PostgreSQL lưu trong bảng hệ thống `pg_statistic`, một dòng cho mỗi cột. Giá trị lớn được TOAST (cắt ra lưu riêng), cùng ý tưởng với chunk ở đây.

## 9. Quyền

Chỉ chủ bảng (hoặc superuser) được `ANALYZE` bảng đó: `42501` nếu không phải chủ, kể cả khi có `SELECT`. Lý do: MCV và histogram là **giá trị thật** của bảng, và `ANALYZE` thay đổi plan của mọi người dùng bảng. PostgreSQL cũng chỉ cho chủ bảng, chủ database hoặc superuser `ANALYZE` (từ bản 17 có thêm quyền `MAINTAIN` để cấp riêng việc này). `ANALYZE` không tên bảng chạy trên các bảng của người gọi và bỏ qua phần còn lại. PostgreSQL bỏ qua kèm cảnh báo, còn loopdb chưa có thông báo `NOTICE` nên bỏ qua im lặng.

`EXPLAIN` vẫn cần `SELECT` như trước. Số dòng ước lượng không lộ gì thêm cho người đã có `SELECT`: họ tự `count(*)` được.

## 10. Số đo

Ngày 2026-12-27, máy dev Windows 11, `cargo test --release --test statistics -- --nocapture`. Bảng 20.000 dòng ở §1 (mẫu là cả bảng). q-error là `max(ước lượng/thật, thật/ước lượng)`: 1 là đúng, 2 là lệch hai lần về bất kỳ phía nào. Đây là thước đo chuẩn trong tài liệu (Moerkotte, Neumann, Steidl, VLDB 2009), vì chi phí của plan tăng theo **tỉ lệ** sai, không theo hiệu.

| Điều kiện | Thật | Mặc định | q | Sau ANALYZE | q |
|---|---:|---:|---:|---:|---:|
| `cat = 0` | 7.926 | 5 | 1585 | 7.926 | 1,00 |
| `cat = 17` | 17 | 5 | 3,4 | 12 | 1,42 |
| `cat < 100` | 9.119 | 333 | 27 | 9.128 | 1,00 |
| `cat > 900` | 1.201 | 333 | 3,6 | 1.202 | 1,00 |
| `cat IN (1, 2, 3)` | 18 | 15 | 1,2 | 36 | 2,00 |
| `cat <> 0` | 12.074 | 995 | 12 | 12.074 | 1,00 |
| `score < 500` | 429 | 333 | 1,3 | 439 | 1,02 |
| `score BETWEEN 1400 AND 1600` | 3.028 | 5 | 606 | 3.009 | 1,01 |
| `score > 2500` | 420 | 333 | 1,3 | 430 | 1,02 |
| `score >= 1000 AND score < 2000` | 13.409 | 5 | 2682 | 13.404 | 1,00 |
| `tag = 'k07'` | 357 | 5 | 71 | 357 | 1,00 |
| `tag IS NULL` | 2.004 | 5 | 401 | 2.004 | 1,00 |
| `tag IS NOT NULL` | 17.996 | 995 | 18 | 17.996 | 1,00 |
| `cat = 0 AND score < 1000` | 1.323 | 2 | 662 | 1.320 | 1,00 |

Trung vị q-error: **27,4 → 1,00**. Tệ nhất sau `ANALYZE`: 2,00.

Hai dòng tệ nhất (`cat = 17`, `cat IN (1, 2, 3)`) là các giá trị hiếm, mỗi giá trị khoảng 12 dòng. Chúng không đủ phổ biến để vào MCV, nên được giả định chia đều phần còn lại: 12 dòng mỗi giá trị. Số thật dao động quanh 12 do ngẫu nhiên (Poisson, độ lệch chuẩn √12 ≈ 3,5). Không thống kê nào sửa được điều này, trừ việc lưu mọi giá trị. Test chặn tệ nhất ở 2,5 và ghi rõ lý do.

Bảng 60.000 dòng (lấy mẫu 30.000): trung vị 1,00, tệ nhất 1,35 (`cat IN (1, 2, 3)`, thật 80, ước lượng 108). `id >= 45000` ước lượng trong 10% của 15.000.

Join (1.000 × 20.000 dòng, nested loop ép bằng `SET` từ M3, vì hash join rẻ hơn: [loopdb 18](18-join-methods.md)): `Nested Loop (rows=20000)`, thật 20.000, ở cả hai thứ tự viết. Phía `a` tra theo khóa chính: `(rows=1)` mỗi vòng.

## 11. So với hệ thống thật

| | loopdb | PostgreSQL | SQLite | MySQL (InnoDB) |
|---|---|---|---|---|
| Lệnh | `ANALYZE` | `ANALYZE`, và autovacuum tự chạy khi bảng đổi đủ nhiều | `ANALYZE` (hoặc `PRAGMA optimize`) | `ANALYZE TABLE`; thống kê bền, tự cập nhật khi khoảng 10% bảng đổi |
| Mẫu | 30.000 dòng, reservoir | `300 × statistics_target` dòng, lấy theo hai giai đoạn (chọn block rồi chọn dòng) | Đọc cả index | Lấy mẫu một số trang index (`innodb_stats_persistent_sample_pages`, mặc định 20) |
| Lưu gì | rows, null_frac, ndv, MCV, histogram | Như loopdb, thêm độ rộng trung bình, `correlation` (thứ tự vật lý so với thứ tự giá trị, dùng tính chi phí index scan), MCV/histogram cho phần tử mảng; thống kê nhiều cột với `CREATE STATISTICS` | `sqlite_stat1`: số dòng và số dòng trung bình trên mỗi tiền tố của index; `sqlite_stat4` (nếu biên dịch với `SQLITE_ENABLE_STAT4`): một số dòng mẫu của index | Cardinality của từng tiền tố index; histogram (singleton hoặc equi-height) chỉ khi chạy `ANALYZE TABLE … UPDATE HISTOGRAM ON cột` (từ 8.0) |
| Cột không có index | Có thống kê | Có | Không có (chỉ thống kê index) | Chỉ khi tạo histogram |

Điểm khác đáng nói: SQLite và MySQL mặc định chỉ thống kê **index**, vì planner của chúng chủ yếu hỏi "index này lọc được bao nhiêu dòng". PostgreSQL và loopdb thống kê mọi cột, vì điều kiện trên cột không có index vẫn quyết định số dòng đi vào join phía trên.

## 12. Giới hạn (cố ý)

- **Thứ tự join vẫn theo thứ tự viết trong câu lệnh** (M4). Việc chọn index đã theo chi phí từ M2 ([loopdb 17](17-cost-model.md)).
- **Không tự `ANALYZE`.** PostgreSQL có autovacuum: analyze lại khi số dòng đổi vượt `50 + 10% × rows`. Muốn làm thì đếm số dòng bị sửa theo từng bảng trong lúc commit.
- **Giả định độc lập giữa các cột.** `city = 'Hà Nội' AND country = 'VN'` sẽ bị ước lượng quá thấp. PostgreSQL có `CREATE STATISTICS (dependencies, ndistinct, mcv)` cho nhóm cột.
- **Giá trị text rất dài** vào MCV và histogram nguyên vẹn, làm thống kê to ra. PostgreSQL bỏ qua giá trị rộng hơn 1024 byte (chỉ đếm là "khác nhau").
- **Không ước lượng `HAVING`**, và `LIKE` chỉ dùng mặc định. PostgreSQL tách tiền tố cố định của pattern (`'abc%'`) thành một khoảng.
- **Nội suy text chỉ dùng 8 byte đầu.** Các chuỗi có tiền tố chung dài (`'user_000123'`) rơi vào cùng một số. PostgreSQL bỏ tiền tố chung của hai cận trước khi đổi ra số.
- **Chưa có `EXPLAIN ANALYZE`** (chạy thật rồi in số thật bên cạnh ước lượng): trả `0A000`. Đây sẽ là công cụ chính để kiểm M2.

## 13. Kiểm chứng

- 11 unit test trong [stats.rs](../../loopdb/src/sql/stats.rs): mã hóa và giải mã (kể cả sai hình dạng và byte thừa), bảng nhỏ mô tả chính xác (`=`, `<>` không tính NULL, `IN`, `= NULL`), ndv từ mẫu, phân bố lệch vào MCV, giá trị phổ biến vừa phải vẫn là MCV, phần còn lại chia cho các giá trị không phải MCV, nội suy trong một bucket, khoảng không nhân, mặc định, nội suy text, join với hai ndv khác nhau.
- 8 integration test trong [statistics.rs](../../loopdb/tests/statistics.rs): bảng q-error ở §10, bảng được lấy mẫu, join / aggregate / limit / LEFT JOIN, mặc định, giao dịch và `DROP TABLE` và tiền tố tên `t`/`tt`, mở lại database sau khi thống kê nhiều chunk, quyền, cú pháp.
- Mutation: **39/39 bị bắt.** Mỗi mutant bỏ hoặc làm sai một luật ở trên: tỉ lệ NULL, Duj1, ngưỡng MCV, histogram lẫn MCV, mẫu chỉ lấy các dòng đầu, nội suy, `= NULL`, phần chia cho các giá trị không phải MCV, chiều của `<`, khoảng thành tích, khoảng rỗng, join theo `min(ndv)`, `IS NOT NULL`, `IN`, `<>` tính cả NULL, sai hình dạng, byte thừa, trần một dòng của tra cứu duy nhất, điều kiện đếm hai lần, `LEFT JOIN`, trần số nhóm, nhóm NULL, `OFFSET`, chiều cận của index, tên khóa sort, `DROP TABLE` giữ thống kê, chunk cũ không xóa, khóa không có độ dài tên, quyền, `EXPLAIN ANALYZE`, `EXPLAIN` bỏ qua thống kê.

  Lần chạy đầu chỉ bắt 29/40. Mười mutant sống vì test chưa đủ sắc. Ví dụ: khoảng chấp nhận của test ndv rộng tới mức thay Duj1 bằng `d` vẫn qua. Test join có hai phía cùng ndv nên `max` và `min` như nhau. Với `IN`, ước lượng sai của mutant (12) còn gần số thật (18) hơn ước lượng đúng (36), nên chặn theo q-error không bắt được, phải kiểm bằng con số chính xác trên bảng nhỏ. Mutant thứ mười một là nhánh "cột duy nhất" ở §4: tương đương với công thức, nên đã xóa nhánh đó. Sau khi thêm test, chạy lại toàn bộ mutant từ đầu: 39/39.

## Câu hỏi tự kiểm tra

1. Vì sao `ANALYZE` đếm `rows` và `null_frac` trên mọi dòng, nhưng `ndv`, MCV và histogram lại lấy từ mẫu? Nếu bảng có 1 tỉ dòng, phần nào tốn thời gian nhất?
2. Chứng minh Algorithm R cho mỗi dòng cùng xác suất nằm trong mẫu. Nếu thay `next() % rows` bằng `next() % capacity`, phân bố mẫu sai thế nào?
3. Cột `user_id` của bảng `orders` có 10 triệu dòng, 1 triệu khách hàng, mỗi người khoảng 10 đơn. Mẫu 30.000 dòng thấy khoảng bao nhiêu giá trị xuất hiện đúng một lần? Duj1 cho ra khoảng bao nhiêu? Vì sao chỉ lấy `d` thì sai nặng?
4. Vì sao `x >= a AND x < b` không được nhân hai selectivity? Cho một ví dụ mà PostgreSQL và loopdb vẫn ước lượng sai vì giả định độc lập.
5. Join `orders.user_id = users.id`: viết công thức số dòng và giải thích giả định containment. Khi nào giả định đó sai (gợi ý: khách hàng đã bị xóa)?
6. Vì sao `EXPLAIN` không bao giờ in `(rows=0)`?
7. Thống kê lưu trong catalog cùng giao dịch. Nêu một lợi ích và một bất lợi (gợi ý: `ANALYZE` một bảng lớn giữ writer duy nhất của loopdb bao lâu?).

## Bài tập

1. **Đổi số bucket.** Hạ `STATS_TARGET` xuống 10 rồi chạy `cargo test --release --test statistics -- --nocapture`. Dòng nào trong bảng §10 xấu đi? Vì sao các dòng MCV không đổi?
2. **Ước lượng ngây thơ.** Thay Duj1 bằng `d · N / n` (nhân tỉ lệ lên) trong `column_stats`, rồi chạy `distinct_counts_from_a_sample`. Cột 5.000 giá trị cho ra bao nhiêu? Cột duy nhất cho ra bao nhiêu? Vì sao một công thức đúng cho trường hợp này lại sai cho trường hợp kia?
3. **Tự analyze.** Thêm một bộ đếm "số dòng đã đổi từ lần `ANALYZE` trước" cho mỗi bảng, và in cảnh báo trong `EXPLAIN` khi bộ đếm vượt 10%. Bộ đếm nên lưu ở đâu để không làm chậm mọi lần `INSERT`?
4. **`LIKE 'abc%'`.** Đổi điều kiện này thành khoảng `x >= 'abc' AND x < 'abd'` trong bộ ước lượng, rồi viết test so với số thật.
5. **Đọc mã nguồn PostgreSQL.** Mở `src/backend/utils/adt/selfuncs.c`, tìm `var_eq_const` và `ineq_histogram_selectivity`, rồi so với `eq_selectivity` và `ineq_selectivity` ở đây. Kể ra hai trường hợp PostgreSQL xử lý mà loopdb chưa xử lý.
6. **Số nhóm sau bộ lọc.** Ở §1, `HashAggregate` ước lượng 1.001 nhóm, thật là 818. Giả sử một cột có `d` giá trị phân bố đều trên `N` dòng, và bộ lọc giữ ngẫu nhiên `n` dòng. Khi đó xác suất một giá trị còn ít nhất một dòng là khoảng `1 − ((N − n)/N)^(N/d)`. PostgreSQL dùng đúng công thức này trong `estimate_num_groups`.
   - Áp công thức vào `group_rows`. Gợi ý: cần số dòng của bảng chứa cột, và số dòng sau các bộ lọc **của riêng bảng đó**, không gồm điều kiện join.
   - Kiểm lại q-error. Vì sao vẫn không đạt 818?
