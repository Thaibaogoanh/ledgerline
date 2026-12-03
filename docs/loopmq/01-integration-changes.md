# loopmq 01: Thay đổi để làm bus thật cho sổ cái (giai đoạn 3)

[Mục lục tài liệu](../README.md) · [Tài liệu gốc của loopmq](../../loopmq/docs/00-overview.md) · [ledger 01](../ledger/01-overview-and-flows.md)

Khi viết client Java và chạy bộ `EventBusContract` trên broker thật, lộ ra ba chỗ thiếu và hai lỗi. Tài liệu này ghi từng chỗ: triệu chứng, nguyên nhân dưới hệ điều hành, cách sửa, test chứng minh.

| # | Vấn đề | Loại | Sửa ở |
|---|---|---|---|
| 1 | Không có API đọc offset đã commit, nên consumer khởi động lại không biết bắt đầu từ đâu | thiếu | `OffsetFetch` (api key 9) |
| 2 | Hai kết nối produce cùng lúc vào một partition là data race | **lỗi** | mutex mỗi partition, `AppendBatch` |
| 3 | File offset ghi đè tại chỗ, không fsync, nên crash có thể xóa sạch offset | **lỗi** | ghi file tạm → fsync → rename |
| 4 | Api key lạ: broker im lặng, client treo | thiếu | trả lỗi kèm correlation id |
| 5 | `Stop()` treo khi còn client kết nối | thiếu | `shutdown`/`closesocket` theo từng OS |
| 6 | Không có chương trình broker độc lập (chỉ có `mq_demo`) | thiếu | `loopmq-broker` |

## 1. Giao thức (tham chiếu cho client tự viết)

Mọi số nguyên đều **little-endian**: broker ghi từng byte, byte thấp trước. PostgreSQL và Kafka dùng big-endian (network order), nên client Java phải đặt `ByteBuffer.order(LITTLE_ENDIAN)`. `DataInputStream.readInt()` luôn đọc big-endian, vì vậy `LoopMqClient` gọi `Integer.reverseBytes`.

```
request : [len u32][api_key i16][version i16][correlation_id i32][payload]
response: [len u32][correlation_id i32][error i16][payload]
          len = số byte SAU trường len; tối đa 64 MiB (cả hai phía)
string  : [u16 độ dài][UTF-8]
message : [total u32][crc u32][key_len u32][key][val_len u32][val]
          [topic_len u16][topic][partition i32][offset i64][ts i64][tag_count u16][tags]
          total = 4 + độ dài phần sau crc; crc = CRC-32 IEEE (giống java.util.zip.CRC32) trên phần sau crc
```

| api | key | payload yêu cầu | payload trả lời |
|---|---|---|---|
| Produce | 0 | topic, partition i32, count i32, count × ([u32 len][message]) | base_offset i64, count i32 |
| Fetch | 1 | topic, partition i32, offset i64, max_records i32 | count i32, count × ([u32 len][message]) |
| Metadata | 3 | topic (rỗng = tất cả) | danh sách topic/partition |
| CommitOffset | 5 | group, topic, partition i32, offset i64 | (chỉ header) |
| **OffsetFetch** | **9** | group, topic, partition i32 | offset i64 (−1 = chưa commit) |

Số 9 trùng với `OffsetFetch` của Kafka cho dễ nhớ. Hai giao thức không tương thích với nhau.

`correlation_id` cho phép kiểm tra câu trả lời có đúng là của câu hỏi vừa gửi. Client gửi một yêu cầu mỗi lần trên mỗi kết nối, nên nếu id lệch thì luồng byte đã mất đồng bộ (đọc thiếu hoặc thừa ở đâu đó). Mọi byte sau đó đều không đáng tin, nên client **đóng kết nối** chứ không cố đọc tiếp.

## 2. Data race khi nhiều producer

**Triệu chứng.** Broker chạy mỗi kết nối một thread (`TcpServer::HandleClient`). Hai thread gọi `PartitionLog::Append` cùng lúc trên cùng một `std::vector<std::unique_ptr<Segment>>` và cùng một segment. Không có khóa nào, nên đây là undefined behavior theo C++: hai lần `write` có thể đan nhau trong file, hai bản ghi có thể nhận cùng offset, và vector có thể bị `push_back` (khi roll segment) trong lúc thread khác đang đọc.

**Sửa.** Thêm `std::mutex` trong `PartitionLog`, khóa ở `Append`, `Fetch` và `CleanExpiredSegments`. Mỗi partition một khóa, nên các partition vẫn chạy song song. Kafka cũng tuần tự hóa việc ghi vào một partition: mỗi partition chỉ có một log đang ghi.

**Batch phải liền mạch.** Một yêu cầu Produce chứa N bản ghi và trả về `base_offset, count`, tức là ngầm hứa các offset là `base..base+N−1`. Nếu khóa từng `Append`, batch của hai kết nối có thể đan xen, và lời hứa sai. `AppendBatch` giữ khóa trong suốt cả batch.

**Bằng chứng.** Test `broker_over_tcp_concurrent_producers_and_offsets` chạy 4 kết nối × 25 yêu cầu × 2 bản ghi, rồi kiểm tra các `base_offset` đúng là {0, 2, …, 198} và hai bản ghi của mỗi batch đứng cạnh nhau. **Mutation:** bỏ khóa trong `AppendBatch` (quay về khóa từng bản ghi) → test đỏ ở `ASSERT_EQ(b, expect)`. CI chạy cùng test dưới ASan/UBSan. ThreadSanitizer sẽ bắt trực tiếp race cũ; thêm TSan vào CI là việc của giai đoạn 4.

## 3. Offset bền: ghi file tạm, fsync, rename

**Trước:**

```cpp
std::ofstream out(filepath_, std::ios::trunc);   // open(O_WRONLY|O_CREAT|O_TRUNC)
for (...) out << ...;                            // write vào page cache
out.close();                                     // close: KHÔNG có fsync
```

Chuỗi sự kiện khi mất điện:

1. `open(O_TRUNC)`: kernel đặt kích thước file về 0. Metadata này được ghi vào journal của filesystem sau vài giây (ext4 mặc định commit mỗi 5 s).
2. `write`: dữ liệu mới chỉ nằm trong page cache.
3. Mất điện. Journal đã ghi "file dài 0 byte", còn dữ liệu thì chưa xuống đĩa. Khi khởi động lại, file **rỗng**.

Kể cả không mất điện, chỉ broker crash giữa bước 1 và bước 2 cũng để lại file rỗng, vì truncate đã xảy ra trong kernel.

**Sau** (`StateStore::FlushToDisk`):

```
fopen(offsets.dat.tmp, "wb") → fprintf ... → fflush      // buffer stdio → page cache
fsync(fd)       (Windows: _commit = FlushFileBuffers)      // page cache → thiết bị
rename(tmp, offsets.dat)  (Windows: MoveFileExA REPLACE_EXISTING | WRITE_THROUGH)
fsync(thư mục cha)   (chỉ POSIX)                            // để chính việc rename được bền
```

Vì sao đúng:

- `rename(2)` trên POSIX là **nguyên tử** với người đọc: bất kỳ ai mở `offsets.dat` cũng thấy file cũ hoặc file mới, không bao giờ thấy nửa file.
- `fsync` file tạm **trước** rename để bảo đảm khi tên mới trỏ tới inode mới thì dữ liệu của inode đó đã nằm trên đĩa. Bỏ bước này thì có thể rename đã bền mà dữ liệu chưa, tức là file mới rỗng hoặc rác. Đây chính là sự cố "ext4 zero-length files" năm 2009, sau đó ext4 thêm `auto_da_alloc` để vá một phần cho ứng dụng quên fsync.
- `fsync` thư mục: rename thay đổi **thư mục** chứ không thay đổi file. Muốn rename sống sót sau mất điện thì phải fsync thư mục cha (xem [OS 02](../os/02-page-cache-and-fsync.md)).
- Trên NTFS, `MoveFileEx(MOVEFILE_REPLACE_EXISTING)` là thao tác thay thế; cờ `MOVEFILE_WRITE_THROUGH` chỉ trả về khi thao tác đã được flush. NTFS journal hóa metadata, nên không có bước "fsync thư mục" tương ứng.

`SaveOffset` chỉ trả `true` khi mọi bước thành công. `HandleCommitOffset` trả `InternalError` cho client nếu không bền được: **không bao giờ báo OK cho một commit chưa nằm trên đĩa.**

Giá phải trả: mỗi commit là một lần ghi lại toàn bộ file, cộng hai lần fsync, tức O(số group × số partition). Kafka làm khác: offset là bản ghi trong topic nội bộ `__consumer_offsets` (append, có compaction). Đó là hướng nâng cấp khi số group lớn.

**Bằng chứng.** Test `state_store_atomic_replace_survives_reopen` để lại một file `.tmp` rác (giả lập crash giữa ghi và rename), mở lại, và vẫn thấy offset đúng của lần rename cuối. Test Java `kill_9_broker_keeps_acknowledged_records_and_committed_offsets` giết hẳn process broker rồi kiểm tra offset.

## 4. Api key lạ: trả lỗi thay vì im lặng

Trước đây `HandleRequest` trả về vector rỗng với api key lạ, và `HandleClient` không gửi gì. Client đứng ở `recv()` chờ câu trả lời mãi mãi, hoặc tới khi hết `SO_RCVTIMEO` nếu có đặt. Giờ broker đọc `correlation_id` (byte 4..8 của payload) và trả `InvalidRequest`. Test Java gửi byte thô `api_key=42` rồi kiểm tra correlation id 77 và mã lỗi 5 được trả về.

## 5. `Stop()` với client còn kết nối: Linux và Windows khác nhau

`TcpServer::Stop()` phải đánh thức các thread đang block. Accept thread nằm trong `accept()`, mỗi client thread nằm trong `recv()`. Hành vi lại khác theo OS:

| Thao tác từ thread khác | Linux | Windows (Winsock) |
|---|---|---|
| `close(fd)` trên socket đang `accept()` | **không** đánh thức; thread ngủ tiếp | `closesocket` đánh thức (`WSAEINTR`) |
| `shutdown(fd, SHUT_RDWR)` trên socket đang `recv()` | đánh thức, `recv` trả 0 | **không** hủy `recv` đang chờ |
| `closesocket` trên socket đang `recv()` | (n/a) | đánh thức |

Vì vậy `Stop()` làm hai việc. Trên mọi OS, nó `shutdown` socket lắng nghe và mọi socket client. Riêng Windows, nó `closesocket` thêm các socket client và **xóa chúng khỏi danh sách**, để `HandleClient` biết là không được đóng lần nữa.

Vì sao phải tránh đóng hai lần: số handle hay số fd được **tái sử dụng**. Giữa hai lần `close`, một `accept()` mới có thể nhận đúng số đó, và lần `close` thứ hai sẽ đóng nhầm kết nối của người khác. Trên Linux, gọi `close` một fd mà thread khác còn đang dùng cũng là kiểu race này, nên Linux chỉ dùng `shutdown` và để thread client tự đóng.

## 6. Bài học về test runner: thread trong static constructor

Test C++ ban đầu **chạy ngay trong constructor của biến toàn cục**: macro `TEST` tạo một object static mà constructor gọi luôn hàm test. Test broker tạo thread, và thread mới không bao giờ chạy: process treo vĩnh viễn ở test đầu tiên dùng thread.

Đã xác nhận bằng thực nghiệm: in log ngay sau `Connect()` trong thread thì không dòng nào xuất hiện; chuyển test sang chạy từ `main()` thì thread chạy bình thường.

Cơ chế khả dĩ nhất (MinGW-w64; chưa đọc tới mã CRT để khẳng định): constructor toàn cục chạy trong giai đoạn khởi tạo CRT, trước `main`. Thread mới khởi động cũng phải đi qua phần khởi tạo của CRT (TLS callbacks), phần này chờ giai đoạn khởi tạo kết thúc. Mà giai đoạn đó lại đang chờ thread kết thúc, nên hai bên chờ nhau. Trên Windows nói chung, làm việc nặng trong giai đoạn khởi tạo (giống `DllMain`) là cấm kỵ vì lý do tương tự (loader lock). Bài học không phụ thuộc vào cơ chế: **đừng chạy logic trong static initializer**.

Sửa: macro `TEST` giờ chỉ **đăng ký** test vào một danh sách, `main()` mới chạy chúng. Đây cũng là cách GoogleTest làm.

## 7. `loopmq-broker`

```
loopmq-broker --data DIR [--host 127.0.0.1] [--port 9092] [--fsync every|flush|never] [--verbose]
```

Chương trình in đúng một dòng `loopmq-broker listening on HOST:PORT` khi socket đã bind, để script và test chờ được. Sau đó nó chạy tới khi nhận SIGINT/SIGTERM. Không cần tắt êm: mọi Produce đã ACK đều đã fsync, mọi CommitOffset đã OK đều đã fsync và rename, nên `kill -9` an toàn. Test Java dùng đúng `kill -9`.

Cổng mặc định 9092 trùng với Redpanda trong `exchange/compose.yml`. Khi chạy cả hai thì đặt `--port` khác.

## 8. Test list

`mq_tests` (CI: Linux g++, Linux clang + ASan/UBSan, Windows MSVC): **19/19**, trong đó 3 test mới:

- [x] `state_store_atomic_replace_survives_reopen`: ghi, ghi đè, file `.tmp` rác, mở lại
- [x] `protocol_offset_fetch_roundtrip`
- [x] `broker_over_tcp_concurrent_producers_and_offsets`: 4 producer song song, batch liền mạch, Fetch đúng nội dung, OffsetFetch −1 rồi 120, api key lạ trả lỗi, `Stop()` khi còn client, khởi động lại thấy log và offset

Phía Java (`LoopMqEventBusTest`, chạy broker thật): 10 test contract + 3 test crash/giao thức. Xem [ledger 01 §7](../ledger/01-overview-and-flows.md#7-test-list-giai-đoạn-3).

## Câu hỏi tự kiểm tra

1. Vì sao khóa từng `Append` là chưa đủ cho một yêu cầu Produce có nhiều bản ghi?
2. Bỏ bước fsync file tạm nhưng giữ rename. Sau mất điện có thể thấy gì?
3. Vì sao phải fsync thư mục sau rename trên Linux mà không cần trên NTFS?
4. Trên Linux, vì sao không `close()` socket của client từ thread `Stop()`?
5. Client nhận câu trả lời có correlation id khác cái vừa gửi. Vì sao đóng kết nối là đúng?
