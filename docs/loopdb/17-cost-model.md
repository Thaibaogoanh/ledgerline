# loopdb 17: Cost model: chọn đường truy cập theo chi phí đo được

[Mục lục tài liệu](../README.md) · [loopdb 16: thống kê và ước lượng số dòng](16-statistics.md) · [loopdb 07: tầng SQL (planner, EXPLAIN)](07-sql-layer.md) · [loopdb 05: B+tree](05-btree.md) · [loopdb 03: page cache](03-cache-and-snapshots.md)

Code: [cost.rs](../../loopdb/src/sql/cost.rs) (hằng số, chi phí từng node), [plan.rs](../../loopdb/src/sql/plan.rs) (`access_candidates`, `order_satisfied`, bước 9 của `plan_select`), [explain.rs](../../loopdb/src/sql/explain.rs), [session.rs](../../loopdb/src/sql/session.rs) (`SET enable_*`), công cụ đo [cost_calibrate.rs](../../loopdb/examples/cost_calibrate.rs), test [cost_model.rs](../../loopdb/tests/cost_model.rs).

Milestone M2 của hướng query engine. [M1](16-statistics.md) ước lượng được **số dòng**. Bài này biến số dòng thành **chi phí**, và để planner chọn plan rẻ nhất.

## 0. Vì sao cần

Trước M2, planner chọn index bằng cách chấm điểm ([loopdb 07 §5.2](07-sql-layer.md)): có điều kiện bằng trên cột có index thì dùng index. Luật đó đúng khi điều kiện giữ ít dòng, và sai khi điều kiện giữ gần hết bảng.

Bảng `orders` 100.000 dòng, `status` lệch: 95% `'done'`, 4% `'open'`, 1% `'stuck'`, có index trên `status`.

```
EXPLAIN SELECT * FROM orders WHERE status = 'stuck';
Index Scan using orders_status on orders  (cond: status = 'stuck')  (cost=7.50..9727.50 rows=1080)
  Filter: orders.status = 'stuck'

EXPLAIN SELECT * FROM orders WHERE status = 'done';
Seq Scan on orders  (cost=0.00..100000.00 rows=95020)
  Filter: orders.status = 'done'

SET enable_seqscan = off;   -- ép dùng index, như planner cũ
EXPLAIN SELECT * FROM orders WHERE status = 'done';
Index Scan using orders_status on orders  (cond: status = 'done')  (cost=7.50..855187.50 rows=95020)
```

Cùng một cột, cùng một index: với `'stuck'` index rẻ hơn 10 lần, với `'done'` index đắt hơn 8,5 lần. Planner cũ dùng index cho cả hai. Lý do index đắt: mỗi entry của index phải tra lại dòng theo khóa chính, tức một lần đi từ gốc B+tree xuống lá. Full scan đọc các lá nối tiếp nhau.

## 1. Đọc chi phí trong EXPLAIN

```
Limit  (cost=7.50..95.50 rows=10)
->  Index Scan using orders_created on orders  (cost=7.50..880007.50 rows=100000)
```

- **Đơn vị**: đọc một dòng trong full scan một bảng đã nằm trong cache, kèm một phép so sánh. Trên Linux, 1 đơn vị khoảng 160–260 ns (§3). `cost=100000` của full scan 100.000 dòng nghĩa là "100.000 dòng full scan", không phải mili giây.
- **Hai số `S..T`**, như PostgreSQL. `S` (startup) là chi phí trước khi node trả dòng đầu tiên. `T` (total) là chi phí trả hết các dòng. Index scan có `S = 7,5`: đi từ gốc xuống lá đầu tiên. Sort và aggregate có `S = T`: chúng phải đọc hết đầu vào trước khi trả dòng nào.
- **LIMIT dùng `S` và `T`**: node chỉ chạy tới khi đủ dòng thì tốn `S + f × (T − S)`, với `f` là phần dòng cần. 10 dòng trên 100.000 cho `7,5 + 10⁻⁴ × 880.000 = 95,5`. Đó là lý do `ORDER BY created LIMIT 10` đọc index (95) thay vì full scan rồi sort (412.000): §5.

## 2. Mô hình

Như `costsize.c` của PostgreSQL, chi phí có hai loại.

1. **CPU theo dòng**: giải mã một dòng, kiểm một điều kiện, bước qua một entry của index, đi từ gốc B+tree xuống để tìm một dòng.
2. **Trang không có trong cache**: phải `pread` từ file (hoặc WAL), kiểm checksum, đưa vào cache. Bảng vừa cache thì coi là đã "nóng". Khi đó chi phí của trang là CPU, đã nằm trong chi phí theo dòng.

Ký hiệu: `N` dòng của bảng, `P` trang lá (ANALYZE đếm), `C` trang của cache, `R` dòng mà đường truy cập đi qua (trước các filter khác), `k` số điều kiện được kiểm trên mỗi dòng, `depth(P) = 1 + ⌈log₃₀₀ P⌉`, `miss = max(0, 1 − C/P)`.

| Đường truy cập | Startup | Total |
|---|---|---|
| Full scan | 0 | `N × (ROW + k × OP) + P × miss × SEQ_MISS` |
| Range trên khóa chính | `depth(P) × DESCENT` | `S + R × (ROW + k × OP) + (R/N × P) × miss × SEQ_MISS` |
| Range trên index phụ | `depth(index) × DESCENT` | `S + R × (ENTRY + depth(P) × DESCENT + miss × RANDOM_MISS + ROW + k × OP)` |
| Sort `n` dòng | `T` của đầu vào + `n × log₂ n × SORT` | bằng startup |
| Hash aggregate | `T` của đầu vào + `n × OP × (số biểu thức)` | bằng startup |
| Nested loop | `S_ngoài + S_trong` | `T_ngoài + (số dòng ngoài) × T_trong` |

Khác biệt chính giữa hai dòng giữa của bảng: range trên khóa chính đọc dòng **theo thứ tự trang**, nên mỗi trang chỉ đọc một lần. Index phụ trả entry theo thứ tự của cột được index. Khóa chính của các entry liên tiếp nằm rải rác, nên **mỗi dòng** là một lần tra từ gốc, và có thể là một lần đọc trang từ file.

## 3. Hằng số: đo, không đoán

[cost_calibrate.rs](../../loopdb/examples/cost_calibrate.rs) dựng bảng `t(id PRIMARY KEY, k, v, pad)`. `k` là một hoán vị giả ngẫu nhiên của `id`, nên index trên `k` đi qua các dòng theo thứ tự khóa chính ngẫu nhiên. Công cụ đo từng thao tác, mỗi số là trung vị của 5 lần chạy, rồi chia cho thời gian của một dòng full scan.

```bash
cargo run --release --example cost_calibrate 200000   # số dòng
```

Đo ngày 2026-12-28 trên Linux (WSL2, Ubuntu 24.04), bản release:

| Thao tác | 10.000 dòng | 100.000 dòng | 200.000 dòng | Hằng số chọn |
|---|---|---|---|---|
| Một dòng full scan + 1 điều kiện | 194 ns | 262 ns | 162 ns | `ROW + OP` = 1 (đơn vị) |
| Một phép so sánh | 0,23 | 0,14 | 0,19 | `OPERATOR` = 0,2 |
| Một dòng qua index phụ (bảng trong cache) | 4,9 | 6,7 | 9,3 | `INDEX_ENTRY` 0,5 + `DESCENT_LEVEL` 2,5 × depth |
| Sort, mỗi dòng mỗi log₂ n | 0,07 | 0,14 | 0,25 | `SORT` = 0,2 |
| Trang thiếu trong cache, khi scan | | | 25,5 µs = 158 | `SEQ_PAGE_MISS` = 160 |
| Trang thiếu trong cache, khi tra một dòng | | | 27,2 µs = 168 | `RANDOM_PAGE_MISS` = 170 |

Ba điều đáng chú ý:

1. **Một phép so sánh bằng khoảng 0,2 lần đọc một dòng.** PostgreSQL có `cpu_operator_cost / cpu_tuple_cost = 0,0025 / 0,01 = 0,25`. Hai hệ thống viết khác nhau mà ra tỉ lệ gần nhau.
2. **Tra một dòng qua index phụ đắt dần khi bảng lớn**: 4,9 lên 9,3 lần, dù độ sâu B+tree chỉ từ 2 lên 3. Phần tăng thêm là cache của CPU: bảng 200.000 dòng (32 MB) lớn hơn L3, nên mỗi lần đi từ gốc xuống chạm vùng nhớ nguội. `DESCENT_LEVEL = 2,5` khớp với bảng lớn. Với bảng nhỏ, mô hình đánh giá index hơi đắt (6,5 so với 4,9 đo được). Lệch theo hướng an toàn: bảng nhỏ thì full scan cũng rẻ.
3. **Đọc trang từ file tốn ~25 µs dù dữ liệu đã nằm trong page cache của OS.** Số này gồm `pread` 8 KiB, kiểm CRC32 bằng phần mềm, cấp phát `Arc<Page>`, và tìm/xóa trong CLOCK cache. Tỉ lệ random/seq là **1,06**. PostgreSQL mặc định `random_page_cost / seq_page_cost = 4`, con số dành cho đĩa quay, nơi đọc ngẫu nhiên phải chờ đầu đọc di chuyển. Trên SSD người ta hạ xuống 1,1–1,5. Ở đây "đĩa" là page cache của OS nên hai loại gần bằng nhau. Cái đắt là **số lần** đọc: full scan đọc mỗi trang một lần cho khoảng 50 dòng, index phụ đọc một trang cho mỗi dòng.

**Phát hiện phụ: trên Windows mọi thứ chậm hơn khoảng 10 lần.** Cùng code, cùng máy: một dòng full scan tốn 1,9 µs trên Windows và 0,2 µs trên Linux. Riêng việc lặp qua B+tree (chưa giải mã dòng) là 1.270 ns so với 66 ns. Mỗi dòng cấp phát hai `Vec` (khóa và giá trị), và bộ cấp phát mặc định của Windows chậm hơn nhiều với cấp phát nhỏ, dày đặc. Hằng số được đo trên Linux, nơi CI và triển khai thật chạy. Tỉ lệ giữa các thao tác trên Windows cũng khác (index 3,1 lần thay vì 9,3), nên cost model của một hệ thống thật phải hiệu chỉnh trên đúng nền tảng nó chạy. Bớt cấp phát trên mỗi dòng là việc của M6 (thực thi theo vector).

## 4. Cache: vì sao chỗ giao nhau dịch chuyển

Cùng câu truy vấn, cùng bảng 200.000 dòng (khoảng 4.000 trang lá), chỉ đổi kích thước cache. `full` và `index` là thời gian thật khi ép từng plan bằng `SET`. `planner` là plan được chọn khi để mặc định.

Cache 4096 trang (cả bảng nằm trong cache):

| Độ chọn lọc | full | index | nhanh hơn | planner |
|---|---|---|---|---|
| 0,1% | 47,5 ms | 0,34 ms | index | index |
| 0,5% | 53,5 ms | 2,3 ms | index | index |
| 1% | 54,8 ms | 4,4 ms | index | index |
| 2% | 47,6 ms | 11,7 ms | index | index |
| 5% | 48,1 ms | 21,4 ms | index | index |
| 10% | 48,2 ms | 51,1 ms | full | index (chậm hơn 6%) |
| 20% | 66,8 ms | 76,9 ms | full | full |
| 50% | 58,5 ms | 256,6 ms | full | full |

Cache 64 trang (bảng lớn gấp 60 lần cache):

| Độ chọn lọc | full | index | nhanh hơn | planner |
|---|---|---|---|---|
| 0,1% | 141 ms | 5,7 ms | index | index |
| 0,5% | 147 ms | 37,6 ms | index | index |
| 1% | 164 ms | 55,8 ms | index | index |
| 2% | 145 ms | 119 ms | index | index |
| 5% | 142 ms | 289 ms | full | full |
| 10% | 146 ms | 610 ms | full | full |
| 20% | 167 ms | 1.080 ms | full | full |
| 50% | 135 ms | 2.702 ms | full | full |

Chạy thêm bảng 50.000 dòng (1.000 trang). Tổng cộng 32 ô, planner chọn plan nhanh hơn ở 29 ô. Ba ô sai đều nằm ở chỗ giao nhau, nơi hai plan gần bằng nhau: chậm hơn plan tốt nhất 6%, 4% và 28%. Ô 28% là bảng 50.000 dòng ở 20%: với bảng nhỏ, mô hình đánh giá index hơi đắt (§3, điều 2). Ở 10% của bảng 200.000 dòng, lần chạy trước đo ra thứ tự ngược lại (index 43 ms, full 50 ms): hai plan nằm trong khoảng nhiễu của nhau.

So với planner cũ (luôn dùng index khi có): ở 50% với cache nhỏ, nó chạy 2.702 ms thay vì 135 ms, **chậm 20 lần**.

Khi bảng nằm trong cache, index thắng tới khoảng 5–10% số dòng. Khi cache chỉ có 64 trang, chỗ giao nhau tụt xuống khoảng 2–5%: mỗi dòng qua index gần như chắc chắn phải đọc một trang từ file, trong khi full scan đọc mỗi trang đúng một lần. Một quy tắc cứng kiểu "dùng index khi giữ dưới 5%" sẽ sai ở một trong hai trường hợp.

Đây là `effective_cache_size` của PostgreSQL. loopdb lấy thẳng kích thước cache thật (`Options::cache_pages`). Mô hình `miss = 1 − C/P` lạc quan: nó coi phần cache đang có thuộc về đúng bảng này, trong khi cache là của chung. PostgreSQL dùng công thức Mackert–Lohman cho số trang đọc lặp lại trong index scan, cũng xấp xỉ tương tự.

**Trước khi hiệu chỉnh trang thiếu, planner chọn sai một ô khác**: 2% với cache nhỏ, index 112 ms, full scan 139 ms, planner chọn full. Hằng số lúc đó là số ước chừng (130 và 180 cho hai loại trang thiếu). Thay bằng số đo (160 và 170), mô hình dự đoán 112 ms cho index và 134 ms cho full scan, khớp cả hai.

## 5. ORDER BY và LIMIT: index như một cách sắp xếp

`SELECT * FROM orders ORDER BY created LIMIT 10` có hai plan:

| Plan | Chi phí | Vì sao |
|---|---|---|
| Full scan → Sort → Limit | 412.193 | phải đọc và sort cả 100.000 dòng mới biết 10 dòng nhỏ nhất |
| Index scan trên `created` → Limit | 95,5 | index đã theo thứ tự `created`, dừng sau 10 dòng |

Không có LIMIT thì ngược lại: đọc hết qua index tốn 880.008 (mỗi dòng một lần tra), full scan rồi sort tốn 412.193. Planner chọn sort.

Vì vậy bước 9 của `plan_select` đánh giá **cả câu truy vấn** cho mỗi ứng viên (`cost::select_costs`). Ứng viên nào trả dòng đúng thứ tự thì `sort_needed = false`, và LIMIT được tính theo `S + f × (T − S)`. Ứng viên được cân gồm cả "đọc toàn bộ index" (không có điều kiện nào), chỉ để lấy thứ tự.

**Bẫy NULL.** Mã hóa khóa của loopdb đặt NULL là `0x00`, tức **đầu tiên**. `ORDER BY` của PostgreSQL (và loopdb) đặt NULL **cuối cùng** khi tăng dần. Nếu dùng thứ tự của index trên một cột có NULL, các dòng NULL sẽ ra đầu: sai kết quả, không chỉ chậm. `order_satisfied` chỉ chấp nhận thứ tự của index khi mỗi cột sắp xếp không thể NULL trong kết quả: `NOT NULL`, thuộc khóa chính, hoặc là cột bị giới hạn bởi khoảng (`nk >= 0` loại NULL). Test `a_nullable_index_does_not_replace_the_sort` tắt sort (`SET enable_sort = off`) để mọi plan có index đều hấp dẫn, rồi kiểm NULL vẫn ở cuối.

Các trường hợp khác `order_satisfied` nhận ra:

- `WHERE status = 'stuck' ORDER BY id`: entry của index là `status ++ id`. Với `status` cố định, entry theo thứ tự `id`, không cần sort.
- `ORDER BY ... DESC`: chưa có scan ngược, luôn sort.

## 6. Join: chọn từng bảng là đủ

Với nested loop theo thứ tự viết trong câu lệnh, chi phí là `T₀ + rows₀ × T₁ + rows₀₁ × T₂ + …`. Số dòng của từng bước không phụ thuộc vào đường truy cập: mọi đường đều áp cùng tập điều kiện. Vậy đổi đường truy cập của bảng `k` chỉ đổi `T_k`, không đổi phần còn lại. Chọn tốt nhất cho từng bảng, từ ngoài vào trong, cho đúng tổ hợp tốt nhất. Khi thứ tự join cũng được chọn (M4) thì không còn đơn giản vậy: số tổ hợp tăng theo giai thừa, phải dùng quy hoạch động ([loopdb 19](19-join-order.md)).

M3 thêm hash join và merge join. Lập luận trên vẫn đúng với một sửa đổi: merge join phụ thuộc thứ tự của bảng đầu tiên, nên planner duyệt mọi đường đi của bảng đầu, và với mỗi đường chọn riêng từng bảng sau ([loopdb 18 §6](18-join-methods.md)).

## 7. Đường nóng không đọc thống kê

Planner dựa trên chi phí phải trả một cái giá mà planner theo luật không phải trả: đọc thống kê. Với truy vấn ngắn, cái giá đó lớn hơn chính truy vấn. Ba bước giữ cho nó gần bằng 0.

**1. Plan thắng bất kể thống kê thì không cần thống kê** (`prune_dominated` trong `plan.rs`):
- `WHERE id = $1` (đủ khóa chính hoặc index unique) trả tối đa một dòng: không plan nào rẻ hơn.
- Range trên khóa chính khi không có index phụ nào cạnh tranh: nó đọc một tập con các dòng của full scan, theo cùng thứ tự, nên không bao giờ đắt hơn. Ngoại lệ: phiên tắt index scan mà không tắt full scan.

Đây là phần lớn tải của ledger và loopkube.

**2. Cache thống kê đã giải mã, theo phiên** (`StatsCache` trong `cost.rs`). Giải mã MCV và histogram (hàng trăm giá trị, nhiều chuỗi) tốn khoảng 29 µs cho một bảng 4 cột.

**3. Dấu (stamp) thay vì so sánh bytes.** Cache phải biết thống kê trong snapshot của câu lệnh có còn là cái đã giải mã không. So sánh cả bytes nghĩa là phải đọc chúng: 4 chunk 1 KiB qua một range trên catalog, 12 µs. Giờ `ANALYZE` ghi thêm khóa `"h" 0x00 <len><table>` chứa FNV-1a 64 bit của bytes đã mã hóa, trong cùng transaction với các chunk. Planner chỉ đọc khóa này (một lần đọc điểm). Nó đọc và giải mã chunk khi dấu khác với dấu trong cache.

Vì sao là hash nội dung, không phải bộ đếm: bộ đếm bị `ROLLBACK` cùng với một `ANALYZE` bị hủy. `ANALYZE` kế tiếp sẽ dùng lại đúng số đó cho thống kê khác, trong khi cache đã giữ số đó từ lúc plan bên trong transaction bị hủy. Với hash, cùng dấu nghĩa là cùng nội dung. Đụng hash chỉ làm planner dùng thống kê của một trạng thái bảng khác: plan kém hơn, không bao giờ sai dòng. Test `cached_statistics_follow_every_analyze` kiểm bốn trường hợp: `ANALYZE` lại, `ANALYZE` bị rollback, `ANALYZE` của phiên khác, `DROP` rồi tạo lại bảng. Bỏ so sánh dấu thì test đỏ ngay.

Đo trên Linux, cùng một bảng 5.000 dòng đã `ANALYZE`, ba lần chạy:

| | HEAD (trước M2) | sau M2 |
|---|---|---|
| range ngắn trên khóa chính (3 dòng) | 5,4 / 7,5 / 6,7 µs | 5,6 / 7,3 / 5,7 µs |
| `WHERE id = $1` | 5,3 / 6,9 / 4,9 µs | 4,9 / 4,3 / 3,9 µs |
| chỉ lập plan, có index phụ cạnh tranh (đọc dấu, cache trúng, tính chi phí) | | 4,0 µs |

Thứ tự sửa, để thấy vì sao phải đo: bản đầu đọc và giải mã thống kê mỗi plan, range ngắn từ 6 lên **35 µs**. Thêm cache theo bytes: 19–25 µs. Đo từng phần (`read stats bytes: 12 µs`) mới thấy phần còn lại nằm ở việc đọc, không phải giải mã. Thêm dấu và bước 1: về bằng HEAD.

**Lỗi mà test bắt được khi làm việc này.** Lấy kích thước cache cho planner lúc đầu được viết là `db.stats().cache.capacity`, trong `Session::new`. `stats()` khóa mutex trạng thái chung. Trên một database đã "broken" (một thread panic giữa chừng, [loopdb 14](14-panic-safety.md)) mutex đó bị poison, nên tạo session panic thay vì trả lỗi `57P02`. Test `panic_safety` đỏ ngay. Giờ `Database::cache_pages()` đọc một trường thường, không khóa.

## 8. `SET enable_seqscan` và bạn bè

```sql
SET enable_seqscan = off;     -- on/off, true/false, yes/no, 1/0, có thể trong nháy đơn
SET enable_indexscan = off;
SET enable_sort = off;
SHOW enable_seqscan;
```

Như PostgreSQL, tắt không phải là cấm: đường bị tắt được cộng `DISABLED = 10¹⁰`. Bảng không có index nào thì full scan vẫn chạy dù `enable_seqscan = off`. Dùng để: so sánh hai plan bằng thời gian thật (§4 làm vậy), và test rằng mọi plan trả cùng kết quả (`every_forced_plan_returns_the_same_rows`, 9 truy vấn × 5 tổ hợp).

Khác PostgreSQL: `SET` ở đây không bị `ROLLBACK` hoàn tác, và chỉ ba tên này có tác dụng. Các tên khác vẫn được nhận và bỏ qua như trước (driver gửi chúng khi kết nối).

## 9. Thống kê phiên bản 2

`ANALYZE` giờ đếm thêm số trang lá (`BTree::leaf_pages`: đi xuống lá trái nhất rồi theo liên kết anh em). Định dạng thống kê lên phiên bản 2. Thống kê phiên bản 1 (ghi bởi M1) vẫn đọc được, với số trang "không biết" (0). Planner khi đó ước lượng 50 dòng mỗi trang. Bảng chưa từng `ANALYZE` cũng dùng ước lượng này với `DEFAULT_ROWS = 1000`. Phiên bản lạ vẫn bị từ chối như trước.

## 10. So với PostgreSQL

| | loopdb | PostgreSQL |
|---|---|---|
| Đơn vị | một dòng full scan trong cache | một trang đọc tuần tự (`seq_page_cost = 1`) |
| CPU | `ROW` 0,8, `OPERATOR` 0,2, `INDEX_ENTRY` 0,5 | `cpu_tuple_cost` 0,01, `cpu_operator_cost` 0,0025, `cpu_index_tuple_cost` 0,005 |
| Trang | `SEQ_PAGE_MISS` 160, `RANDOM_PAGE_MISS` 170, chỉ khi bảng lớn hơn cache | `seq_page_cost` 1, `random_page_cost` 4, luôn tính, bớt bằng `effective_cache_size` |
| Thứ tự vật lý | luôn coi index phụ là ngẫu nhiên | thống kê `correlation`: index trên cột tăng theo thời gian chèn gần như tuần tự |
| Index-only scan | không có | có (khi visibility map cho phép) |
| Hằng số đến từ | đo trên máy này | mặc định chung, người vận hành chỉnh |

Hằng số của PostgreSQL không được đo cho máy của bạn. Đó là lựa chọn có chủ đích: một bộ số ổn định dễ dự đoán hơn số đo dao động. Hệ quả là trên SSD hay khi dữ liệu nằm hết trong RAM, người vận hành phải tự chỉnh `random_page_cost`.

## 11. Giới hạn (cố ý)

- **Không có `correlation`.** Index trên cột tăng dần theo thứ tự chèn (`created_at`) thực ra đọc trang gần như tuần tự. loopdb vẫn tính mỗi dòng một lần đọc ngẫu nhiên, nên đánh giá cao chi phí loại index này.
- **Cache được coi là nóng hoặc chia đều.** Lần chạy đầu sau khi khởi động (cache lạnh) chậm hơn mô hình nói.
- **Chi phí tính trên Linux.** Trên Windows tỉ lệ khác (§3). Planner chọn plan theo tỉ lệ, nên có thể sai quanh chỗ giao nhau trên Windows.
- **Không có scan ngược** (`ORDER BY ... DESC` luôn sort), **không có index-only scan**.
- **Thứ tự join vẫn cố định** (M4, [loopdb 19](19-join-order.md)). Lúc viết bài này chỉ có nested loop; hash join và merge join đến ở M3 ([loopdb 18](18-join-methods.md)), cùng cách chọn theo chi phí.
- **Không có `EXPLAIN ANALYZE`.** So sánh ước lượng với thực tế vẫn dùng `cost_calibrate`.

## 12. Kiểm chứng

- [cost_model.rs](../../loopdb/tests/cost_model.rs), 13 test:
  - chọn theo độ chọn lọc và độ lệch;
  - planner luôn chọn đúng plan có chi phí nhỏ nhất trong các plan ép được (9 truy vấn);
  - `ORDER BY ... LIMIT` qua index;
  - bẫy NULL;
  - mọi plan cùng kết quả;
  - cache nhỏ dịch chỗ giao nhau;
  - `UPDATE`/`DELETE` cũng chọn theo chi phí;
  - `SET`/`SHOW`;
  - định dạng chi phí;
  - cache thống kê theo dấu (§7);
  - range khóa chính không cần thống kê;
  - **chi phí trong `EXPLAIN` đúng công thức §2**: test tự viết lại công thức từ hằng số và thống kê của bảng (full scan, tra khóa chính, sort, LIMIT trên sort và trên scan, nested loop, đường bị tắt), rồi so với số `EXPLAIN` in;
  - thứ tự index nhiều cột: cột cố định bởi `=` trong ORDER BY, cột có thể NULL sau cột bị giới hạn.
- Unit test `roundtrip` trong `stats.rs`: đọc thống kê phiên bản 1.
- Mọi test có sẵn vẫn xanh, kể cả so sánh kết quả với SQLite và các test access path ở [sql.rs](../../loopdb/tests/sql.rs).
- Mutation testing: 40 mutant trên `cost.rs`, `plan.rs`, `catalog.rs`, `session.rs`, `btree.rs`, `exec.rs`, `stats.rs`. Lần đầu chỉ diệt được **22/40**: các test quyết định chỉ thấy plan nào thắng, nên công thức đổi mà plan không đổi thì không ai biết (bỏ chi phí điều kiện, bỏ page miss của full scan, sort tuyến tính, inner của nested loop chỉ tính một lần...). Thêm `explain_costs_follow_the_documented_formulas`, test thứ tự index nhiều cột và test `leaf_pages_counts_each_leaf_once` (cây mới là 1 lá, mỗi lần insert tách tối đa 1 lá). Hai nhánh code hóa ra tương đương nên bị xóa: kiểm tra "row id ẩn" trong `order_satisfied` (bảng không có khóa chính thì danh sách cột khóa rỗng, không cột ORDER BY nào khớp được) và kiểm tra "LIMIT trên sort không dừng sớm" (chi phí khởi động của sort bằng chi phí tổng, nên phần "dừng sớm" bằng 0). Kết quả: **37/37** mutant còn áp dụng được bị diệt. Còn một mutant tương đương được ghi lại: cache bỏ qua kiểu cột. Chưa có `ALTER TABLE` nên kiểu cột không đổi được mà dấu vẫn giữ nguyên. Kiểm tra đó được giữ lại cho lúc có `ALTER`.

## Câu hỏi tự kiểm tra

1. Vì sao `status = 'done'` (95%) qua index lại đắt hơn full scan, dù index "tìm đúng chỗ"? Đắt hơn ở bước nào?
2. Range trên khóa chính và range trên index phụ cùng đi qua `R` dòng. Vì sao công thức của index phụ có `depth(P) × DESCENT` và `RANDOM_MISS` cho mỗi dòng, còn khóa chính thì không?
3. Vì sao chỗ giao nhau giữa index và full scan là ~10% khi bảng nằm trong cache, nhưng ~2% khi cache nhỏ? Mô hình dùng con số nào để biết điều đó?
4. `ORDER BY created LIMIT 10` chọn index, `ORDER BY created` (không LIMIT) chọn sort. Viết hai phép tính dẫn tới hai lựa chọn đó.
5. Vì sao index trên một cột có thể NULL không thay được bước sort cho `ORDER BY` cột đó? Khi nào thì thay được?
6. PostgreSQL đặt `random_page_cost = 4`, loopdb đo ra tỉ lệ 1,06. Cả hai có cùng đúng không? Một server PostgreSQL có toàn bộ dữ liệu trong RAM nên chỉnh gì?
7. Vì sao chọn đường truy cập cho từng bảng của nested loop riêng rẽ vẫn cho tổ hợp tốt nhất, và vì sao M4 không làm như vậy được?

## Bài tập

1. **`correlation`.** Trong `ANALYZE`, tính tương quan giữa thứ tự của cột và thứ tự khóa chính trên mẫu (hệ số Spearman). Dùng nó để nội suy chi phí index phụ giữa "mỗi dòng một trang ngẫu nhiên" và "đọc tuần tự", như `cost_index` của PostgreSQL. Thêm một cột `created` tăng dần vào `cost_calibrate` và kiểm planner chọn index ở độ chọn lọc cao hơn.
2. **Scan ngược.** Thêm `RangeIter` chạy ngược (cần liên kết về trang lá trước, hoặc một stack đường đi), rồi cho `order_satisfied` nhận `ORDER BY ... DESC`. Nhớ NULL: theo thứ tự ngược thì NULL ra cuối, khớp với `DESC NULLS FIRST`?
3. **Hiệu chỉnh trên Windows.** Chạy `cost_calibrate` trên Windows, so tỉ lệ với bảng ở §3. Với hằng số Linux, tìm một độ chọn lọc mà planner chọn sai trên Windows.
4. **Bớt cấp phát.** `RangeIter::step` chép khóa và giá trị ra hai `Vec` cho mỗi dòng. Cho nó trả về slice mượn từ trang đang giữ, đo lại một dòng full scan trên Windows và Linux.
5. **Top-N sort.** `ORDER BY v LIMIT 10` hiện sort cả bảng. Dùng một heap 10 phần tử khi có LIMIT, đổi `sort_cost` thành `n × log₂(limit)`, và kiểm chỗ giao nhau với index đổi thế nào.
