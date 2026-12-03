# OS 05: Thay file nguyên tử, đóng socket đúng cách, và vì sao round trip không phải hằng số

[Mục lục tài liệu](../README.md) · [OS 02: Page cache và fsync](02-page-cache-and-fsync.md) · [OS 03: epoll, io_uring, IOCP](03-epoll-and-io-models.md)

Giai đoạn 3 gặp ba hiện tượng ở tầng hệ điều hành. Ba hiện tượng này cũng hay gặp trong phỏng vấn và trong sự cố production:

1. Ghi đè một file nhỏ (file offset của loopmq) sao cho crash lúc nào cũng không mất.
2. Dừng một server có thread đang block trong `accept`/`recv`, khi hành vi khác nhau giữa Linux và Windows.
3. Đo thấy một câu lệnh SQL "lúc 100 µs, lúc 350 µs" trên cùng một máy.

## 1. Thay một file nguyên tử và bền

### Mẫu chuẩn

```c
fd = open("f.tmp", O_WRONLY|O_CREAT|O_TRUNC, 0644);
write(fd, data, n);          // vào page cache
fsync(fd);                   // (1) dữ liệu + metadata của inode mới xuống đĩa
close(fd);
rename("f.tmp", "f");        // (2) đổi entry thư mục: nguyên tử
dfd = open(".", O_RDONLY|O_DIRECTORY);
fsync(dfd);                  // (3) entry thư mục mới xuống đĩa
```

| Bước | Bỏ đi thì sao |
|---|---|
| (1) `fsync` file | Sau mất điện, rename có thể đã bền trong khi khối dữ liệu chưa. Kết quả: `f` trỏ tới inode rỗng hoặc rác. Đây là vụ "ext4 zero-length files" (2009): ext4 dùng delayed allocation, chưa cấp khối khi `write`. Sau vụ đó ext4 thêm heuristic `auto_da_alloc`, ép flush khi phát hiện mẫu "ghi đè bằng rename" |
| (2) `rename` | Ghi tại chỗ (`O_TRUNC` rồi `write`): crash giữa chừng để lại file rỗng hoặc nửa vời. Không có trạng thái trung gian nào an toàn |
| (3) `fsync` thư mục | Rename nằm trong page cache của thư mục. Mất điện có thể đưa `f` về **bản cũ**. Không hỏng, nhưng một commit đã báo OK bị mất, tức là vi phạm độ bền |

`rename(2)` trên cùng một filesystem được POSIX bảo đảm nguyên tử **với người đọc khác**: mọi `open("f")` thấy file cũ hoặc file mới. Độ bền sau mất điện là chuyện của bước (1) và (3), POSIX không nói gì về chúng.

PostgreSQL gói mẫu này thành hàm `durable_rename()` (fsync file, rename, fsync thư mục) và dùng cho các file nhỏ như `postgresql.auto.conf`. Dữ liệu lớn của database thì không dùng cách này: ghi lại cả file mỗi lần thay đổi là O(kích thước). Vì vậy dữ liệu lớn đi qua WAL (xem [loopdb 03](../loopdb/03-wal-and-recovery.md)).

### Windows

| POSIX | Windows | Ghi chú |
|---|---|---|
| `fsync(fd)` | `FlushFileBuffers(h)` (CRT: `_commit(fd)`) | cần handle có quyền ghi |
| `rename` đè file có sẵn | `MoveFileEx(..., MOVEFILE_REPLACE_EXISTING)` | `rename()` của CRT **thất bại** nếu đích tồn tại |
| `fsync` thư mục | không có tương đương; NTFS journal hóa metadata | `MOVEFILE_WRITE_THROUGH`: chỉ trả về khi thao tác đã flush |
| | `ReplaceFile` | giữ ACL/thuộc tính của file cũ, có thể tạo bản backup |

loopmq dùng `MoveFileExA(tmp, file, REPLACE_EXISTING | WRITE_THROUGH)`. Xem [loopmq 01 §3](../loopmq/01-integration-changes.md#3-offset-bền-ghi-file-tạm-fsync-rename).

## 2. Đóng socket: `close`, `shutdown`, FIN, RST

### Hai lời gọi, hai nghĩa

- `shutdown(fd, how)` tác động lên **kết nối TCP**. `SHUT_WR` gửi FIN ("tôi không gửi nữa", half-close), nhưng vẫn nhận được. `SHUT_RD` đánh dấu không nhận nữa. Mọi tiến trình hay thread đang giữ fd đều thấy ảnh hưởng ngay.
- `close(fd)` tác động lên **file descriptor**. Nó giảm reference count của file description, và chỉ khi về 0 thì kernel mới thật sự đóng kết nối (gửi FIN). Nếu `fork()` hoặc `dup()` còn giữ bản sao thì kết nối vẫn sống.

Mặc định, đóng kết nối gửi FIN và dữ liệu còn trong send buffer vẫn được gửi nốt. Với `SO_LINGER {on, 0}`, `close` gửi **RST** và bỏ dữ liệu chưa gửi. Cách này cũng tránh TIME_WAIT, nhưng bên kia nhận lỗi `ECONNRESET`. Cũng gửi RST khi đóng socket mà receive buffer còn dữ liệu chưa đọc, nên client đóng sớm có thể làm server thấy "connection reset".

### Đánh thức thread đang block

Thread A đang ngủ trong `recv(fd)`, thread B muốn dừng nó:

| | Linux | Windows |
|---|---|---|
| B gọi `shutdown(fd, SHUT_RDWR)` | A thức dậy, `recv` trả 0 (EOF) | không hủy `recv` đang chờ (quan sát được trong test của loopmq: `Stop()` treo) |
| B gọi `close(fd)` | **không** đánh thức A một cách đáng tin; tệ hơn, số fd có thể được cấp lại ngay cho `accept()` khác, A sẽ đọc nhầm kết nối | `closesocket` hủy lời gọi đang chờ, A nhận lỗi |
| Socket đang `accept()` | `shutdown` làm `accept` trả lỗi; `close` thì không | `closesocket` làm `accept` trả lỗi |

Vì vậy `TcpServer::Stop()` của loopmq gọi `shutdown` trên mọi OS. Riêng Windows, nó `closesocket` thêm và xóa handle khỏi danh sách để thread client không đóng lại lần nữa. Server dựa trên event loop (epoll, giai đoạn 4) tránh được cả vấn đề này: không thread nào block trong `recv`. Muốn dừng thì ghi vào một `eventfd` (hoặc self-pipe) để `epoll_wait` thức dậy.

### TIME_WAIT và khởi động lại trên cùng cổng

Bên nào đóng kết nối **trước** sẽ giữ trạng thái TIME_WAIT trong 2×MSL: từ khoảng 30 giây tới vài phút tùy OS. TIME_WAIT để gói tin trễ của kết nối cũ không lọt vào kết nối mới cùng bộ 4 (IP, cổng hai đầu). Khi server bị `kill -9`, kernel đóng mọi socket của nó. Muốn `bind` lại đúng cổng ngay:

- Linux cần `SO_REUSEADDR` trên socket lắng nghe. `TcpListener::bind` của Rust đặt sẵn trên Unix. Thiếu nó, `bind` trả `EADDRINUSE` trong lúc còn TIME_WAIT.
- Trên Windows, `SO_REUSEADDR` mang nghĩa khác và **nguy hiểm**: cho phép process khác chiếm cổng đang được dùng. Muốn chặn chiếm cổng thì dùng `SO_EXCLUSIVEADDRUSE`.

`ServerProcess` (fixture test Java) thử khởi động lại tối đa 50 lần, cách nhau 200 ms, vì lý do này.

## 3. Thread trong giai đoạn khởi tạo process

Constructor của biến toàn cục C++ chạy trước `main`, trong lúc CRT đang khởi tạo. Tạo thread rồi **chờ** nó ở đây có thể treo, vì thread mới cũng cần đi qua phần khởi tạo đang dở (TLS callbacks trên Windows/MinGW; loader lock nếu là `DllMain`). loopmq gặp đúng chuyện này với test runner cũ ([loopmq 01 §6](../loopmq/01-integration-changes.md#6-bài-học-về-test-runner-thread-trong-static-constructor)). Quy tắc chung: static initializer chỉ nên gán giá trị, đừng chạy logic.

## 4. Độ trễ loopback không phải là hằng số

Đo trên laptop Windows (2026-12-03), một `SELECT` theo khóa qua JDBC tới loopdb trên `127.0.0.1` cho p50 lúc khoảng 100 µs, lúc khoảng 350 µs. Cùng binary, cùng câu lệnh, chỉ khác lần chạy. Đường đi của một round trip:

```
client: syscall send → TCP/IP stack → loopback (không qua card mạng) → đánh thức thread server
server: thức dậy trên một lõi CPU → recv → parse/plan/execute → send → ... → đánh thức thread client
```

Mỗi bên **ngủ** khi chờ, và chi phí đánh thức phụ thuộc phần cứng:

- **C-state:** lõi rỗi được hạ vào trạng thái ngủ sâu (C3, C6...) để tiết kiệm điện. Thoát ra mất từ vài µs tới hàng trăm µs tùy mức. Laptop chạy pin hoặc ở chế độ "Balanced" hạ rất sâu.
- **P-state:** xung nhịp thấp khi rỗi, cần thời gian để tăng lên. Vài µs xử lý ở xung thấp thành gấp đôi.
- **Lịch của scheduler:** thread được đánh thức có thể bị xếp sang lõi khác, nguội cache.

Hệ quả cho cách đo:

1. Luôn báo **phân vị** (p50, p99) cùng số lần chạy, không báo một con số trung bình.
2. Chạy lặp lại, ghi khoảng dao động. Trước khi so sánh trước/sau một tối ưu, phải chắc chênh lệch lớn hơn độ nhiễu. Ở giai đoạn 3, sau hai lần đo, "extended protocol chậm hơn simple protocol" hóa ra là nhiễu.
3. Benchmark nghiêm túc dùng server cố định cấu hình: power plan hiệu năng cao, tắt C-state sâu, ghim CPU. Hoặc giảm **số round trip** thay vì cố giảm độ trễ của từng round trip. Sổ cái chọn cách thứ hai (JDBC batch, một giao dịch mỗi batch), xem [ledger 01 §5](../ledger/01-overview-and-flows.md#5-một-giao-dịch-cho-cả-batch-và-jdbc-batch).

### Nagle và delayed ACK

Một nguồn trễ kinh điển khác. Nagle giữ gói nhỏ lại tới khi gói trước được ACK. Delayed ACK của bên nhận chờ tới khoảng 40 ms (Linux) hoặc 200 ms (Windows mặc định) để gộp ACK. Mẫu ghi-ghi-đọc (gửi header bằng một `send`, body bằng một `send` khác, rồi chờ trả lời) va đúng hai cơ chế này và tốn thêm cả chục tới trăm ms. Cách chữa:

- Bật `TCP_NODELAY` ở cả hai phía (loopdb, loopmq client Java, pgjdbc đều bật).
- Quan trọng hơn: gom cả message vào **một** lần `write`. loopdb chỉ flush `BufWriter` ở ReadyForQuery. `LoopMqClient` ghi cả frame bằng một `write` qua `BufferedOutputStream`.

## Câu hỏi tự kiểm tra

1. Viết lại mẫu thay file nguyên tử. Bỏ từng bước một: sau mất điện thấy gì?
2. Vì sao `rename()` của C trên Windows không dùng được cho mẫu này?
3. Thread A block trong `recv`. Trên Linux, vì sao thread B không nên `close` fd đó?
4. Server bị kill rồi khởi động lại ngay trên cùng cổng thì báo `EADDRINUSE`. Vì sao? Sửa thế nào trên Linux, và vì sao cách đó nguy hiểm trên Windows?
5. Bạn đo một tối ưu cho 300 µs → 250 µs trên laptop. Bạn cần thêm gì trước khi tin con số đó?
