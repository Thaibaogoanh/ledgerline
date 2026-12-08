# loopdb 10: Fuzz parser và giao thức: hai lỗi hạ được server

[Mục lục tài liệu](../README.md) · [loopdb 07: SQL](07-sql-layer.md) · [loopdb 08: giao thức PostgreSQL](08-pg-wire-protocol.md) · [loopdb 09: mất điện](09-power-loss.md)

Code: [tests/fuzz.rs](../../loopdb/tests/fuzz.rs), giới hạn độ sâu trong [parser.rs](../../loopdb/src/sql/parser.rs) (`MAX_EXPR_DEPTH`), `Msg::count` và `SlotGuard` trong [pgwire.rs](../../loopdb/src/pgwire.rs).

## 1. Vì sao phải fuzz, và vì sao không dùng cargo-fuzz

Parser SQL và bộ đọc message của giao thức PostgreSQL nhận **byte từ mạng**. Với chúng, "đầu vào sai thì trả lỗi" là chưa đủ: chúng không được **panic**, **treo**, hay **làm chết process**, vì hậu quả lan ra ngoài kết nối gây lỗi:

| Sự cố trong một thread kết nối | Hậu quả với cả server |
|---|---|
| panic | slot kết nối bị rò (bộ đếm không giảm). Sau `max_connections` lần, server từ chối mọi người ("too many clients") |
| panic khi đang giữ `Mutex` | mutex bị *poison*, mọi `.lock().unwrap()` sau đó panic theo, database ngừng hoạt động |
| tràn stack | **không phải panic**: Rust abort cả process, mọi kết nối chết |

`cargo-fuzz` (libFuzzer) cần Rust nightly và crate `libfuzzer-sys`. loopdb không có dependency, và máy dev không tải được crates.io. Vì vậy fuzzer được viết ngay trong `cargo test`:

- **Đột biến có seed** (mutation-based) trên một **corpus** gồm các câu lệnh hợp lệ. Đột biến gồm: xoá đoạn, chèn token, nhân đôi đoạn, cắt cụt, đổi byte, và lặp các mảnh dễ lồng sâu (`(`, `- `, `NOT `, `'a'||`). Đổi byte có thể cắt đôi ký tự UTF-8 nhiều byte, đúng chỗ parser viết tay hay sai khi cắt chuỗi.
- **Token ngẫu nhiên** lấy từ bộ từ vựng của ngữ pháp, kèm `\0`, BOM, `𝕏` (4 byte), `日本`.
- Tất định: cùng `LOOPDB_FUZZ_SEED` thì cùng đầu vào. Khi lỗi, test in **đúng chuỗi** gây lỗi.

Thứ fuzzer này thiếu so với libFuzzer: **phản hồi độ phủ** (coverage-guided), tức tự ưu tiên những đầu vào mở ra nhánh code mới. Bù lại, nó chạy trên CI ổn định ở mọi OS.

## 2. Năm test

| Test | Đầu vào | Tính chất |
|---|---|---|
| `parser_never_panics_on_mutated_sql` | 30.000 câu (¾ đột biến corpus, ¼ token ngẫu nhiên) | `parse_sql` trả Ok/Err, không panic. Kết quả: 3.283 parse được, 26.717 bị từ chối, 0 panic |
| `sql_execution_never_panics_on_mutated_statements` | 3.000 câu đột biến chạy thật qua `Session` trên một DB có dữ liệu | planner + executor không panic; sau đó DB vẫn dùng được (không có lock bị poison) |
| `deeply_nested_input_is_rejected_not_a_stack_overflow` | 100.000 tầng `(`, `- `, `NOT `, `+ 1`, `\|\|`, trên thread có stack 2 MiB (bằng thread kết nối) | trả lỗi `54001`, không abort |
| `expressions_just_below_the_depth_limit_parse_and_execute` | 998 tầng mỗi loại | parse, **thực thi** và drop được trên stack 2 MiB, ra **đúng** giá trị |
| `wire_protocol_survives_mutated_messages` | 400 kết nối TCP thật tới `Server` trong process: startup hợp lệ, sau đó là các message Parse/Bind/Describe/Execute/Sync/Query/Close bị đột biến (đổi byte, **nói dối về độ dài hoặc số phần tử**: 0, -1, `i32::MAX`…, cắt cụt, thêm rác) | không thread `conn-*` nào panic; sau đó mở đủ `max_connections` kết nối mới, mỗi kết nối chạy `SELECT 1` thành công (không rò slot) |

## 3. Lỗi 1: một câu SQL làm chết cả server (tràn stack)

```sql
SELECT ((((((((((…100.000 lần…1))))))))))
```

Parser Pratt gọi đệ quy cho mỗi `(`, mỗi `-` hay `NOT` đứng đầu, nên 100.000 tầng vượt stack 2 MiB của thread. Kết quả là `STATUS_STACK_OVERFLOW` (Linux: `SIGSEGV` trên guard page) và **cả process** chết. Test đầu tiên đã tái hiện đúng như vậy: chính process chạy test bị abort.

Một chi tiết dễ bỏ sót: `1 + 1 + … + 1` **không** đệ quy trong parser, vì vòng lặp Pratt dựng nó lặp. Nhưng cây kết quả lệch trái cao 100.000 tầng, và về sau planner, evaluator, kể cả `Drop` của `Box<Expr>`, đều đệ quy theo chiều cao đó. Nên giới hạn phải đặt trên **chiều cao cây**, không chỉ trên độ sâu đệ quy của parser.

Sửa:

- Parser theo dõi `height` của mỗi biểu thức con vừa dựng. Mỗi lần bọc thêm một node (`Binary`, `Unary`, `Cast`, `IsNull`, `InList`, `Between`, `Like`, `Func`), chiều cao tăng 1. Vượt `MAX_EXPR_DEPTH = 1000` thì trả `54001 stack depth limit exceeded`, cùng SQLSTATE với PostgreSQL.
- Kèm một bộ đếm độ sâu đệ quy của `expr_bp` cho chính stack của parser.
- Test "sát giới hạn" chứng minh 1.000 là ngưỡng an toàn: biểu thức 998 tầng đi trọn vòng parse → plan → eval → drop trên stack 2 MiB. Nếu sau này có ai làm frame của evaluator to ra, test này sẽ đỏ trước khi production bị.

PostgreSQL làm khác: nó đo **byte stack thật** (`check_stack_depth()` so địa chỉ biến cục bộ với điểm bắt đầu, giới hạn `max_stack_depth` = 2 MB). Cách đó chính xác hơn nhưng cần gọi ở mọi hàm đệ quy. loopdb chọn giới hạn theo cấu trúc, đơn giản hơn và đủ, nhờ có test sát giới hạn đi kèm.

## 4. Lỗi 2: số phần tử âm trong Bind/Parse làm panic thread kết nối

Message Bind có các trường đếm `Int16` (số format, số tham số, số format kết quả). Code cũ:

```rust
let nf = m.i16()? as usize;          // client gửi -1
let mut v = Vec::with_capacity(nf);  // -1 as usize = 18.446.744.073.709.551.615 → panic "capacity overflow"
```

Test wire bắt được lỗi này trong lần chạy đầu tiên (400 kết nối, seed 1). Hậu quả đúng như bảng ở §1: panic xảy ra trước dòng `active.fetch_sub(1)`, nên slot kết nối bị rò.

Sửa, theo ba lớp:

1. `Msg::count()` đọc `i16`, giá trị âm thì trả `08P01` (protocol violation). Dùng cho cả 4 trường đếm.
2. `Msg::bytes()` dùng `checked_add` khi tính `pos + n`.
3. **Phòng thủ chiều sâu**: slot kết nối được trả trong `Drop` của `SlotGuard`, và `Drop` chạy cả khi thread unwind vì panic. Một lỗi chưa biết trong tương lai sẽ chỉ hỏng **một** kết nối, không làm cạn slot của cả server.

Rủi ro còn lại, ghi rõ: panic khi đang giữ mutex của database vẫn sẽ poison nó. Cách xử lý triệt để là bắt panic ở ranh giới kết nối và đánh dấu database cần khởi động lại, hoặc dùng lock không poison. Việc này chưa làm.

## 5. Chạy

```bash
cd loopdb
cargo test --release --test fuzz -- --nocapture
LOOPDB_FUZZ_ITERS=1000000 LOOPDB_FUZZ_SEED=42 cargo test --release --test fuzz parser   # dài hơn, seed khác
```

Biến môi trường: `LOOPDB_FUZZ_ITERS` (parser, mặc định 30.000), `LOOPDB_FUZZ_EXEC_ITERS` (3.000), `LOOPDB_FUZZ_WIRE_ITERS` (400), `LOOPDB_FUZZ_SEED` (1). Khoảng 55 giây trên laptop Windows, phần lớn là các lần commit có fsync trong test thực thi và thời gian chờ đọc của test wire.

Sau khi sửa, phép so sánh vi sai với SQLite vẫn khớp 4.803 truy vấn và 3.277 câu lệnh: giới hạn độ sâu không từ chối nhầm truy vấn hợp lệ nào.

## Câu hỏi tự kiểm tra

1. Vì sao tràn stack nguy hiểm hơn panic với một server đa kết nối? `catch_unwind` có cứu được không?
2. `1 + 1 + … + 1` không làm parser đệ quy sâu. Vậy nó làm tràn stack ở đâu, và vì sao giới hạn phải tính trên chiều cao cây?
3. Vì sao test "sát giới hạn" (998 tầng phải chạy được) quan trọng ngang test "quá giới hạn" (100.000 tầng phải bị từ chối)?
4. `-1i16 as usize` bằng bao nhiêu trên máy 64-bit? Vì sao Rust không báo lỗi ở phép ép kiểu này?
5. Fuzzer đột biến có seed thiếu gì so với libFuzzer? Khi nào đáng chuyển sang cargo-fuzz?
