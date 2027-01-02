# 07 — Tầng SQL: từ chuỗi ký tự tới dòng kết quả

[← 06 Kiểm thử](06-testing.md) · [Mục lục](../README.md) · Tiếp: [08 — Giao thức PostgreSQL](08-pg-wire-protocol.md)

Tầng SQL biến `SELECT owner FROM accounts WHERE id = $1` thành các lần gọi `BTree::range` trên một snapshot. Mã nằm ở `loopdb/src/sql/`, khoảng 5.000 dòng, không dùng thư viện ngoài.

## 1. Luồng một câu lệnh

```
"SELECT a.owner, sum(e.amount) ... WHERE a.id = $1"
   │ lexer.rs      ký tự → token          (Ident, Int, Str, Param, Sym)
   ▼
   │ parser.rs     token → AST            (Statement::Select { items, from, filter, ... })
   ▼
   │ session.rs    chọn giao dịch:        autocommit → begin_read() / begin_write()
   │                                      đang BEGIN → dùng txn của session
   ▼
   │ plan.rs       AST + catalog → Plan   phân giải tên, suy kiểu $n,
   │                                      chọn access path, đẩy WHERE xuống join
   ▼
   │ exec.rs       Plan + params → dòng   quét B+tree, lọc, join, gom nhóm, sắp xếp
   ▼
   sink(row)  ──► pgwire.rs gửi DataRow  (hoặc test gom vào Vec)
```

| File | Dòng | Việc | Đọc kèm |
|---|---|---|---|
| `value.rs` | 394 | `Value`, `DataType`, mã hóa dòng, **mã hóa key giữ thứ tự** | §3 |
| `lexer.rs` | 199 | Tách token, gấp chữ thường, chuỗi `'it''s'`, comment | §2 |
| `ast.rs` | 233 | Cây cú pháp, chưa phân giải tên | §2 |
| `parser.rs` | 1027 | Recursive descent cho câu lệnh, **Pratt** cho biểu thức | §2 |
| `catalog.rs` | 232 | Định nghĩa bảng/index lưu trong B+tree trang 1 | §4 |
| `plan.rs` | 1305 | Binder + planner | §5 |
| `exec.rs` | 987 | Đánh giá biểu thức, quét, join, aggregate, DML, DDL | §6 |
| `explain.rs` | 253 | In plan kiểu PostgreSQL | §5.4 |
| `session.rs` | 387 | Máy trạng thái giao dịch | §7 |

**Tập SQL hỗ trợ:**

- **Kiểu dữ liệu:** `BIGINT` (cùng `INT`, `INTEGER`, `SMALLINT`), `TEXT` (cùng `VARCHAR(n)`, `CHAR`), `BOOLEAN`.
- **DDL:** `CREATE TABLE [IF NOT EXISTS]` (PK một cột hoặc nhiều cột, `NOT NULL`), `DROP TABLE [IF EXISTS]`, `CREATE [UNIQUE] INDEX`.
- **DML:** `INSERT ... VALUES (...), (...) [ON CONFLICT DO NOTHING] [RETURNING]`, `UPDATE ... SET ... [WHERE] [RETURNING]`, `DELETE ... [WHERE] [RETURNING]`.
- **SELECT:**
  - các mệnh đề `WHERE`, `[INNER|LEFT] JOIN ... ON`, join bằng dấu phẩy, `GROUP BY`, `HAVING`, `ORDER BY ... [DESC]` (theo vị trí, alias hoặc biểu thức), `LIMIT`, `OFFSET`;
  - aggregate `count(*)`, `count`, `sum`, `min`, `max`.
- **Biểu thức:**
  - toán tử `+ - * / % ||`, so sánh, `AND/OR/NOT`, `IS [NOT] NULL`, `[NOT] IN`, `[NOT] BETWEEN`, `[NOT] LIKE`;
  - ép kiểu `CAST` và `::`;
  - hàm `coalesce`, `lower`, `upper`, `length`, `abs`.
- **Câu lệnh khác:** `BEGIN/COMMIT/ROLLBACK`, `SET` (chấp nhận rồi bỏ qua), `SHOW`, `EXPLAIN`.

Không có số thập phân: tiền lưu bằng `BIGINT` đơn vị nhỏ nhất (đồng, cent), như hầu hết hệ thống sổ cái. Số thực làm tròn sai (`0.1 + 0.2 ≠ 0.3`), một lỗi không thể chấp nhận trong kế toán.

## 2. Lexer và parser

### 2.1 Lexer

Lexer quét byte một lần. Ba quy tắc quan trọng:

- **Định danh không trích dẫn bị gấp về chữ thường**, như PostgreSQL: `SELECT Owner` và `select owner` là một. Định danh trong `"..."` giữ nguyên hoa/thường và **không bao giờ là từ khóa**, nên tạo được bảng tên `"order"`.
- Trong chuỗi, `''` là một dấu nháy (chuẩn SQL). Không có escape kiểu `\n`, vì `standard_conforming_strings = on`.
- Số có dấu chấm trả lỗi `0A000` kèm lời giải thích, không âm thầm cắt phần thập phân.

### 2.2 Parser câu lệnh: recursive descent

Mỗi luật ngữ pháp là một hàm: `statement()` → `select_body()` → `select_items()`, `table_ref()`... Hàm nhìn token hiện tại để quyết định nhánh. Ngữ pháp SQL chỉ cần nhìn trước 1–2 token (`peek`, `peek_at(1)`), nên không cần bộ sinh parser.

Danh sách `RESERVED` giải quyết một mơ hồ kinh điển: trong `FROM t WHERE x`, `WHERE` không được hiểu là alias của `t`.

### 2.3 Parser biểu thức: Pratt

Biểu thức có độ ưu tiên: `a = 1 OR b = 2 AND c = 3` phải thành `a = 1 OR (b = 2 AND c = 3)`. Pratt parser giải quyết bằng một vòng lặp và một bảng **binding power** (bp):

```
expr_bp(min_bp):
    left = prefix()                         // số, chuỗi, cột, (expr), NOT x, -x, hàm
    loop:
        op, bp = toán tử trung tố tiếp theo
        if bp <= min_bp: break              // toán tử này thuộc về tầng gọi bên ngoài
        right = expr_bp(bp)                 // vế phải phải "dính" chặt hơn bp
        left = Binary(op, left, right)
    return left
```

| bp | Toán tử (giống PostgreSQL) |
|---|---|
| 1 | `OR` |
| 2 | `AND` |
| 3 | `NOT` (tiền tố) |
| 4 | `IS [NOT] NULL` |
| 5 | `= <> < <= > >=` |
| 6 | `BETWEEN`, `IN`, `LIKE` |
| 7 | `\|\|` |
| 8 | `+ -` |
| 9 | `* / %` |
| 10 | `-` một ngôi |
| 11 | `::kiểu` |

**Vì sao `10 - 3 - 2 = 5` (kết hợp trái).** Sau khi đọc `10 -`, ta gọi `expr_bp(8)`. Nó đọc `3`, gặp `-` có bp 8 ≤ 8 nên dừng và trả `3`. Kết quả là `(10 - 3)`, rồi vòng ngoài mới xử lý `- 2`. Muốn kết hợp phải (như `^`), ta gọi `expr_bp(bp - 1)`.

Test `parser::tests` kiểm tra độ ưu tiên, kết hợp trái, `NOT BETWEEN/IN/LIKE`, `-5` được gộp thành hằng số (để planner nhận ra `id = -5` dùng được index), và mã lỗi `42601`.

## 3. Mã hóa giá trị và key

### 3.1 Dòng (value của B+tree)

```
u16 số cột | bitmap NULL (ceil(n/8) byte) | giá trị các cột khác NULL
  BIGINT → 8 byte little-endian ; BOOLEAN → 1 byte ; TEXT → u32 độ dài + UTF-8
```

Kiểu không nằm trong dòng: schema trong catalog cho biết cách đọc từng cột. Số cột nằm ở đầu để phát hiện dòng không khớp schema.

### 3.2 Key giữ thứ tự (memcomparable)

B+tree chỉ biết so sánh **byte** (`memcmp`). Muốn nó phục vụ `ORDER BY id`, `WHERE id > 5` hay khóa chính nhiều cột, ta mã hóa sao cho **thứ tự byte = thứ tự giá trị SQL**:

| Giá trị | Mã hóa | Vì sao |
|---|---|---|
| NULL | `00` | Nhỏ hơn mọi giá trị khác |
| khác NULL | `01` + phần dưới | |
| BIGINT v | 8 byte **big-endian** của `v XOR 2^63` | Big-endian: byte quan trọng nhất đứng trước. Lật bit dấu: −1 (`0xFFFF...`) thành `0x7FFF...` < 0 thành `0x8000...` |
| BOOLEAN | `00` / `01` | |
| TEXT | byte UTF-8, `00` thay bằng `00 FF`, kết thúc `00 01` | Dấu kết thúc nhỏ hơn mọi byte nội dung, nên `"ab" < "ab\0" < "abc"` |

Mỗi cột tự biết mình kết thúc ở đâu (self-delimiting), nên:

- key nhiều cột chỉ là **nối** các cột;
- tiền tố cột chính là tiền tố byte: mọi dòng có `account_id = 7` nằm liền nhau trong cây, trong khoảng `[enc(7), succ(enc(7)))`.

`prefix_successor(p)` là chuỗi nhỏ nhất lớn hơn mọi chuỗi bắt đầu bằng `p`: tăng byte cuối khác `FF`, cắt phần sau. Test `value::tests` kiểm tra thứ tự cho `i64::MIN..MAX`, text chứa byte 0, và key nhiều cột.

Cùng ý tưởng có trong CockroachDB, TiDB và MyRocks (tên gọi "memcomparable format"). PostgreSQL không cần cách này vì B-tree của nó gọi hàm so sánh theo kiểu dữ liệu. Đổi lại, mỗi lần so sánh trong PostgreSQL là một lời gọi hàm thay vì `memcmp`.

### 3.3 Bố cục lưu trữ của một bảng

| B+tree | Key | Value |
|---|---|---|
| Bảng có PK | `enc(cột PK...)` | dòng đầy đủ |
| Bảng không PK | `enc(rowid)`, `rowid` tăng dần lưu trong catalog | dòng đầy đủ |
| Index phụ | `enc(cột index...) ‖ key PK` | key PK |

Gắn key PK vào cuối key index làm mọi entry index là duy nhất, kể cả index không UNIQUE. Kiểm tra UNIQUE chỉ cần quét khoảng có tiền tố `enc(cột index)` xem có entry nào không. NULL không bao giờ xung đột, đúng chuẩn SQL.

Đây là kiểu **clustered index** (dòng nằm ngay trong cây PK), giống InnoDB và SQLite `WITHOUT ROWID`. PostgreSQL thì khác: heap tách riêng, index trỏ tới `ctid`.

## 4. Catalog

Catalog là một B+tree như mọi bảng khác, gốc cố định ở **trang 1**:

| Key | Value |
|---|---|
| `"t\0" + tên bảng` | `TableDef` đã tuần tự hóa: cột, kiểu, NOT NULL, vị trí PK, trang gốc, các index, `next_rowid` |
| `"i\0" + tên index` | tên bảng sở hữu (để kiểm tra trùng tên) |

Hệ quả quan trọng: **DDL có tính giao dịch miễn phí.** `CREATE TABLE` sửa catalog trong cùng `WriteTxn`, nên:

- `BEGIN; CREATE TABLE x ...; ROLLBACK` không để lại gì;
- một reader đang giữ snapshot cũ vẫn thấy schema cũ;
- crash giữa DDL được WAL xử lý như mọi giao dịch.

Test `transactions_follow_postgres_semantics` kiểm tra điều này. PostgreSQL cũng có DDL giao dịch (catalog của nó là các bảng `pg_class`, `pg_attribute`...). MySQL thì không: DDL tự commit.

## 5. Planner

### 5.1 Binder: phân giải tên và suy kiểu

Mỗi bảng trong FROM chiếm một đoạn liên tiếp trong "dòng gộp":

```
FROM accounts a JOIN entries e
dòng gộp: [a.id, a.owner, a.frozen | e.account_id, e.entry_id, e.amount, e.memo]
           0     1        2          3             4           5         6
```

- `Expr::Column { table: Some("e"), name: "amount" }` thành `BExpr::Col(5)`.
- Tên không có tiền tố mà khớp hai bảng → lỗi `42702` (ambiguous). Không khớp bảng nào → `42703`.

**Suy kiểu tham số.** JDBC gửi `Parse("... WHERE id = $1")`, thường không kèm kiểu, rồi hỏi lại bằng `Describe`. Binder suy kiểu từ ngữ cảnh:

| Ngữ cảnh | Kiểu của `$n` |
|---|---|
| `cột = $n`, `$n < cột`, `cột IN ($n)` | kiểu của cột |
| `INSERT INTO t VALUES ($n)`, `SET cột = $n` | kiểu cột đích |
| `$n + 1`, `LIMIT $n` | bigint |
| `$n \|\| 'x'`, `LIKE $n` | text |
| không có ngữ cảnh | text |

Hằng chuỗi so với cột số (`id = '2'`) được ép kiểu ngay lúc bind, giống quy tắc "unknown literal" của PostgreSQL. Nhờ vậy planner vẫn dùng được index.

### 5.2 Chọn access path

Với mỗi bảng, `choose_access` xét các "khóa có thứ tự": khóa chính và từng index. Với mỗi khóa:

1. Lấy **tiền tố bằng nhau** dài nhất: điều kiện `cột_khóa_i = e` cho i = 0, 1, ..., trong đó `e` "đã biết" (hằng, tham số, hoặc cột của bảng đứng **trước** trong join).
2. Cột kế tiếp có thể có **khoảng**: `>`, `>=`, `<`, `<=` (BETWEEN đã được tách thành hai điều kiện).
3. Điểm = 4 × số cột bằng + 2 × số biên khoảng + 1 nếu là khóa chính. Khóa chính được ưu tiên vì không cần tra thêm từ index về dòng.

Có khóa đạt điểm > 1 thì dùng `Access::Key`, không thì `FullScan`.

> **Đã thay ở M2** ([loopdb 17](17-cost-model.md)): cách chấm điểm trên chọn index cho mọi điều kiện bằng, kể cả `status = 'done'` khớp 95% bảng. Giờ bước 1–2 vẫn sinh ứng viên như trên, nhưng chọn ứng viên rẻ nhất theo cost model (cùng full scan, sort và LIMIT).

**Nguyên tắc đúng đắn: access path chỉ cần trả về tập cha.** Toàn bộ WHERE luôn được đánh giá lại trên mỗi dòng ứng viên (dòng `Filter:` trong EXPLAIN). Vì vậy:

- chọn sai index chỉ làm chậm, không làm sai kết quả;
- NULL trong khoảng không cần xử lý đặc biệt: bộ lọc loại chúng;
- mọi thứ planner không hiểu (OR, LIKE, hàm) vẫn đúng nhờ bộ lọc.

Bộ lọc dư thừa này tốn CPU, nhưng chi phí chính là đọc trang, và phần đó đã được access path giảm.

### 5.3 Join và đẩy điều kiện xuống

Join là **nested loop**, cây lệch trái: với mỗi dòng của bảng 0, duyệt các dòng khớp của bảng 1, và cứ thế. (Từ M3 còn có hash join và merge join, trong cùng khung đệ quy này: [loopdb 18](18-join-methods.md).)

- Mỗi điều kiện con (conjunct) của WHERE được gắn vào **tầng sớm nhất** đã có đủ cột của nó. `a.owner = 'alice'` lọc ngay ở tầng `a`, trước khi đụng tới `entries`.
- Với `INNER JOIN`, conjunct đó còn dùng được để chọn access path của bảng trong.
- `ON e.account_id = a.id` cho bảng trong một khóa "đã biết" (`a.id` của dòng ngoài hiện tại), nên mỗi dòng ngoài chỉ là một lần tra B+tree. Đó là **index nested loop join**.

**LEFT JOIN cần cẩn thận.** Điều kiện WHERE trên bảng bên phải chỉ được đánh giá **sau** khi dòng đã được bù NULL; nó không được dùng để chọn access path. Ví dụ:

```sql
SELECT a.owner FROM accounts a LEFT JOIN entries e ON e.account_id = a.id
WHERE e.account_id IS NULL          -- "tài khoản không có bút toán nào"
```

Nếu đẩy `e.account_id IS NULL` vào phía trong, ta sẽ tìm entry có `account_id` NULL và trả sai. Test `joins` kiểm tra đúng trường hợp này.

### 5.4 EXPLAIN

Output thật của loopdb lúc viết bài này. Từ [loopdb 16](16-statistics.md), mỗi node có thêm số dòng ước lượng `(rows=N)`, lấy từ thống kê của `ANALYZE`; từ [loopdb 17](17-cost-model.md) thêm chi phí `(cost=S..T rows=N)`:

```
EXPLAIN SELECT a.owner, sum(e.amount) AS bal FROM accounts a JOIN entries e ON e.account_id = a.id
WHERE a.owner = 'alice' AND e.amount > 0 GROUP BY a.owner ORDER BY bal DESC LIMIT 5;

Limit
->  Sort  (key: bal DESC)
      ->  HashAggregate  (group: a.owner)
            ->  Nested Loop
                  ->  Index Scan using accounts_owner on accounts a  (cond: owner = 'alice')
                        Filter: a.owner = 'alice'
                  ->  Index Scan using entries_pkey on entries e  (cond: account_id = a.id)
                        Filter: e.account_id = a.id AND e.amount > 0
```

```
EXPLAIN SELECT * FROM entries WHERE account_id = 7 AND entry_id >= 100 ORDER BY account_id LIMIT 10;

Limit
->  Index Scan using entries_pkey on entries  (cond: account_id = 7 AND entry_id >= 100)
      Filter: entries.account_id = 7 AND entries.entry_id >= 100
```

Truy vấn thứ hai **không có Sort**. Quét theo khóa chính đã trả dòng theo thứ tự khóa, nên `ORDER BY` khớp tiền tố khóa chính (chiều tăng) được bỏ qua. Kết hợp với LIMIT, executor dừng sau 10 dòng mà không đọc phần còn lại của cây.

## 6. Executor

### 6.1 Logic ba giá trị

Mọi phép so sánh với NULL cho NULL. `AND` / `OR` theo bảng chân trị của SQL:

| a | b | a AND b | a OR b |
|---|---|---|---|
| FALSE | NULL | **FALSE** | NULL |
| TRUE | NULL | NULL | **TRUE** |
| NULL | NULL | NULL | NULL |

WHERE, ON và HAVING chỉ giữ dòng khi điều kiện là **TRUE**; NULL bị loại như FALSE. Hệ quả hay gặp trong phỏng vấn: `x NOT IN (1, NULL)` không bao giờ TRUE, vì `x <> NULL` là NULL. Test `three_valued_logic` và differential test với SQLite (thường xuyên sinh `NOT IN (..., NULL)`) kiểm tra điều này.

Số học dùng `checked_*`: tràn số → `22003`, chia cho 0 → `22012`. Phép chia nguyên cắt về phía 0 (`-7 / 2 = -3`), giống PostgreSQL và C.

### 6.2 SELECT: đẩy dòng (push), dừng sớm

```
for_each_input ── join_level(0) ── iterate(B+tree range) ──► closure(row)
                                     └─ join_level(1) ── iterate ──► ...
                                          └─ tầng cuối: f(row) → bool (tiếp tục?)
```

- **Đường nhanh** (không aggregate, không cần sort): mỗi dòng đi thẳng từ B+tree ra `sink`, tức ra socket. Đếm OFFSET/LIMIT; đủ LIMIT thì closure trả `false`, các vòng lặp lồng nhau dừng ngay. Bộ nhớ là O(1) theo số dòng.
- **Có aggregate:** gom nhóm bằng `HashMap<Vec<Value>, chỉ số>` (giữ thứ tự gặp lần đầu). Mỗi nhóm có một mảng trạng thái (`Count`, `Sum` có kiểm tra tràn, `Min`, `Max`); aggregate bỏ qua NULL. Không có GROUP BY thì luôn trả **đúng một dòng**, kể cả khi đầu vào rỗng (`count = 0`, `sum = NULL`).
- **Có ORDER BY cần sort:** tính khóa sắp xếp cho mỗi dòng, `sort_by` ổn định, NULL xếp cuối khi tăng (`NULLS LAST`, mặc định của PostgreSQL), rồi mới áp OFFSET/LIMIT.

So với mô hình **Volcano** (iterator kéo `next()` từ trên xuống) của PostgreSQL: mô hình đẩy bằng closure đơn giản hơn trong Rust (không phải giữ trạng thái iterator qua borrow) và là nền của các engine "compiled push" như HyPer. Đổi lại, khó tạm dừng giữa chừng: giao thức PostgreSQL cho phép `Execute` với `max_rows` rồi tiếp tục sau (`PortalSuspended`), và loopdb chưa hỗ trợ việc này (xem doc 08).

### 6.3 UPDATE/DELETE: tránh "Halloween problem"

```
1. collect_targets: quét + lọc, gom (key, dòng) vào Vec
2. với từng dòng: tính dòng mới, kiểm tra NOT NULL / UNIQUE, sửa B+tree và mọi index
```

Nếu vừa quét vừa sửa, `UPDATE t SET id = id + 1000 WHERE id > 0` có thể gặp lại chính dòng vừa chuyển tới key mới và cộng thêm lần nữa, lặp vô hạn. Tên gọi này đến từ IBM năm 1976, khi một lệnh "tăng lương 10% cho ai dưới 25.000 $" cứ tăng mãi. Gom trước rồi mới sửa là cách đơn giản nhất. PostgreSQL tránh được nhờ MVCC: lệnh không thấy phiên bản do chính nó tạo ra.

Khi khóa chính đổi, executor xóa key cũ và chèn key mới; với mỗi index, nếu entry thay đổi thì xóa entry cũ, kiểm tra UNIQUE rồi chèn entry mới. Test ngẫu nhiên `randomized_against_model` (4 seed × 600 thao tác) so cả khóa chính lẫn index `grp` với mô hình `BTreeMap`, để bắt lỗi bảo trì index.

### 6.4 Tính nguyên tử của câu lệnh

Câu lệnh nhiều dòng lỗi giữa chừng (dòng thứ 2 trùng khóa) không cần "undo từng câu lệnh". Ở chế độ autocommit, cả giao dịch bị bỏ. Trong `BEGIN`, lỗi làm hỏng cả giao dịch (§7), giống hệt PostgreSQL. Vì vậy không cần savepoint ngầm.

`ON CONFLICT DO NOTHING` kiểm tra **mọi** ràng buộc duy nhất (khóa chính và mọi UNIQUE index) **trước** khi ghi bất cứ thứ gì của dòng đó. Đây là nền cho consumer idempotent ở giai đoạn 3: `INSERT INTO processed(event_id) VALUES ($1) ON CONFLICT DO NOTHING` trả `INSERT 0 0` nếu sự kiện đã xử lý.

## 7. Session: máy trạng thái giao dịch

```
   Idle ──BEGIN──► Begun ──ghi ngay──► InWrite   (chưa đọc gì nên không thể 40001)
                     │ đọc lần đầu      ghi lần đầu
                     └──► InRead ─────────────────────────► InWrite
    ▲  ◄───────────    │   (snapshot vẫn mới nhất?       │
    │ COMMIT/ROLLBACK  │    không → 40001, Failed)       │
    │                  │ lỗi                             │ lỗi
    │                  ▼                                 ▼
    └──────────────── Failed ◄───────────────────────────┘
       ROLLBACK/COMMIT      (mọi lệnh khác → 25P02)
```

- **Autocommit:** SELECT lấy một snapshot đọc; câu ghi lấy writer slot, chạy, commit (fsync) rồi trả lời.
- **`BEGIN`** chưa lấy snapshot, chưa chiếm writer; câu lệnh đầu tiên chạm dữ liệu mới lấy, giống PostgreSQL ([loopdb 11 §4](11-group-commit.md#4-những-chỗ-dễ-sai)). Hai session BEGIN rồi chỉ đọc thì không chặn nhau và không chặn ai.
- **Ghi sau khi đã đọc trong BEGIN:** xin writer slot. Nếu từ lúc lấy snapshot đã có ai commit (`mx` khác), giao dịch đọc dữ liệu cũ rồi ghi lên sẽ tạo bất thường (write skew, lost update), nên loopdb **từ chối bằng `40001 serialization_failure`** và client chạy lại. Đây là đúng quy tắc `SQLITE_BUSY_SNAPSHOT` của SQLite.
- **Lỗi trong giao dịch** → `Failed`. Mọi lệnh tiếp theo bị từ chối với `25P02` cho tới ROLLBACK; COMMIT ở trạng thái này thực chất là ROLLBACK (tag trả về là `ROLLBACK`), giống PostgreSQL.

**Vì sao mọi giao dịch loopdb đều serializable.** Mọi giao dịch ghi xếp hàng qua một writer. Giao dịch ghi chỉ thấy snapshot mới nhất, vì ghi trên snapshot cũ thì bị 40001. Giao dịch chỉ đọc thấy một snapshot nhất quán. Thứ tự commit vì thế chính là một lịch tuần tự tương đương. PostgreSQL đạt mức SERIALIZABLE bằng SSI (theo dõi phụ thuộc rw giữa các giao dịch chạy song song); loopdb đạt được bằng cách không cho hai writer chạy song song.

Client phải sẵn sàng thử lại khi gặp `40001`. Quy tắc này đúng cả với PostgreSQL ở mức SERIALIZABLE, và back-office ở giai đoạn 3 sẽ có vòng thử lại.

**Chế độ lạc quan** (`--optimistic-txn`, [loopdb 26](26-optimistic-transactions.md)): câu ghi đầu tiên không lấy writer slot, mà ghi trang riêng trên snapshot (`InSpec`). Session ghi lại từng câu lệnh cùng digest của kết quả client đã thấy. COMMIT mới lấy slot: nếu có ai commit trước thì chạy lại các câu lệnh trên trạng thái mới nhất, và chỉ commit khi mọi kết quả giống hệt, nếu không thì trả `40001`. Đó vẫn là một lịch tuần tự, với điểm tuần tự là lúc COMMIT. Slot chỉ bị giữ trong lúc chạy lại, không bao giờ qua mạng.

## 8. Kiểm chứng

| Test | Kiểm tra | Kết quả (2026-12-02) |
|---|---|---|
| `value::tests` (5) | Thứ tự key cho int, text có byte 0, NULL, key nhiều cột; mã hóa dòng | Xanh |
| `lexer` / `parser::tests` (8) | Token, độ ưu tiên, kết hợp trái, NOT IN/BETWEEN/LIKE, mã lỗi | Xanh |
| `tests/sql.rs` (10) | SELECT/WHERE/ORDER/LIMIT, logic ba giá trị, aggregate, join (kể cả LEFT + IS NULL), access path và EXPLAIN, ràng buộc, ON CONFLICT, RETURNING, giao dịch (ROLLBACK DDL, 25P02, 40001), suy kiểu tham số, mở lại DB | Xanh |
| `randomized_against_model` | 4 seed × 600 thao tác, so khóa chính và index phụ với `BTreeMap` | Xanh |
| `tests/diff/sqlite_diff.py` | 20 seed × 400 bước: dữ liệu, sửa đổi và truy vấn ngẫu nhiên (join, LEFT JOIN, GROUP BY/HAVING, IN có NULL, LIKE, BETWEEN, số học) so với SQLite 3.50.4 | **4.803 truy vấn và 3.277 câu lệnh khớp** |
| Mutation | Đổi biên dưới `>=` thành `>` khi quét khoảng | Differential test **đỏ ngay ở seed 1**; đã hoàn lại |

**Vì sao chọn SQLite làm chuẩn so sánh.** SQLite được kiểm thử kỹ nhất trong các SQL engine, có sẵn trong Python, và khớp PostgreSQL ở các phần ta sinh ra. Những chỗ hai bên khác nhau được tránh ngay trong bộ sinh truy vấn:

- SQLite trả NULL khi chia cho 0, PostgreSQL báo lỗi;
- `LIKE` của SQLite mặc định không phân biệt hoa thường (đã bật `PRAGMA case_sensitive_like`);
- boolean trong SQLite là 0/1.

## 9. Giới hạn đã biết

| Giới hạn | Vì sao chấp nhận | Hướng nâng cấp |
|---|---|---|
| Chỉ ba kiểu dữ liệu | Đủ cho sổ cái (tiền là BIGINT đơn vị nhỏ nhất) | `NUMERIC` (số thập phân chính xác), `TIMESTAMPTZ`, `BYTEA` |
| Join chỉ có nested loop (đến M3) | Với index trên khóa join thì là index nested loop, đủ nhanh cho OLTP | Đã thêm hash join và merge join, chọn theo chi phí: [loopdb 18](18-join-methods.md) |
| Planner dựa trên luật, không có thống kê | Dự đoán được, dễ giải thích | Đã có: thống kê ([16](16-statistics.md)), cost model ([17](17-cost-model.md)). Thứ tự join theo chi phí ([19](19-join-order.md)) |
| Không có subquery, CTE, UNION, DISTINCT, window | Back-office không cần ở giai đoạn 3 | Thêm vào binder như các toán tử mới |
| `DROP TABLE` không thu hồi trang | Không có free list (doc 01 §8) | Free list trong trang meta |
| Mỗi câu lệnh parse và plan lại; catalog đọc lại mỗi lần | Đơn giản; prepared statement của giao thức vẫn tránh được parse ở client | Cache plan theo phiên bản schema |
| `ALTER TABLE` chưa có | Bố cục dòng đã có số cột để mở rộng | `ADD COLUMN` với giá trị mặc định NULL |

## 10. Câu hỏi tự kiểm tra

1. Vì sao mã hóa BIGINT phải là big-endian **và** lật bit dấu? Thiếu một trong hai thì thứ tự sai thế nào?
2. Với PK `(account_id, entry_id)`, khoảng byte nào chứa đúng các dòng `account_id = 7 AND entry_id > 100`?
3. Tại sao đánh giá lại toàn bộ WHERE trên mỗi dòng ứng viên lại làm planner "luôn đúng"? Cái giá là gì?
4. Viết một truy vấn mà nếu đẩy điều kiện WHERE vào phía trong LEFT JOIN thì cho kết quả sai.
5. `SELECT count(*), sum(x) FROM t WHERE false` trả gì? Còn khi thêm `GROUP BY g`?
6. Vì sao `BEGIN; SELECT ...; UPDATE ...` có thể nhận 40001 trong loopdb? PostgreSQL ở mức READ COMMITTED xử lý tình huống đó khác thế nào, và vì sao đó là chỗ phát sinh lost update?
7. Halloween problem là gì? MVCC của PostgreSQL tránh nó ra sao?
