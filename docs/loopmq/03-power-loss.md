# loopmq 03: Mô phỏng mất điện: khi nào một bản ghi thật sự bền

[Mục lục tài liệu](../README.md) · [loopmq 02: group commit](02-event-loop-group-commit.md) · [loopdb 09: mất điện cho database](../loopdb/09-power-loss.md) · [exchange 01 §9: mất điện cho outbox](../exchange/01-outbox.md#9-mô-phỏng-mất-điện-bốn-lỗi-trong-bản-đầu) · [OS 02: page cache và fsync](../os/02-page-cache-and-fsync.md)

Code: [disk.hpp](../../loopmq/include/storage/disk.hpp), [segment.cpp](../../loopmq/src/storage/segment.cpp), [partition.cpp](../../loopmq/src/storage/partition.cpp), [state_store.cpp](../../loopmq/src/storage/state_store.cpp). Test: [power_loss_tests.cpp](../../loopmq/tests/power_loss_tests.cpp), [sim_disk.hpp](../../loopmq/tests/sim_disk.hpp).

## 1. Broker hứa gì

| Lời hứa | Ai dựa vào |
|---|---|
| Đã ACK thì không mất, offset không đổi | producer: nhận ACK là thôi gửi lại |
| Consumer đã thấy thì không biến mất | ledger: đã ghi sổ theo bản ghi đó |
| Offset liên tục, không có lỗ | consumer: đọc từ offset đã commit và tin là đủ |
| Commit offset đã OK thì không lùi | consumer group sau khi khởi động lại |

Chaos test ([ledger 03](../ledger/03-chaos-testing.md)) kiểm các lời hứa này với kill -9. Nhưng kill -9 giữ nguyên page cache, nên bỏ hết fsync thì chaos test vẫn có thể xanh. Muốn kiểm fsync phải làm mất đúng những gì chưa xuống đĩa.

## 2. Lớp đĩa

Trước đây segment dùng ba handle: `std::fstream` để ghi nối, `std::ifstream` để đọc và một fd riêng để fsync. Không có chỗ nào để chen đĩa giả vào. Giờ mọi I/O đi qua hai interface nhỏ:

```
Disk      CreateDirs  List  Exists  Open  Rename  Remove  SyncDir
DiskFile  WriteAt(pos)  ReadAt(pos)  Truncate  Size  Sync
            │
            ├─ RealDisk   pwrite/pread/fsync (Linux), _write/_read/_commit (Windows)
            └─ SimDisk    RAM, ghi lại từng thao tác (chỉ trong test)
```

Ba chi tiết đáng chú ý:

- **Vị trí tường minh.** Không có con trỏ file ẩn, nên một lần ghi lỗi không làm lệch lần ghi sau.
- **`Sync()` lỗi thì lỗi mãi.** Sau một fsync lỗi, Linux có thể đánh dấu trang bẩn là sạch, nên lần fsync sau trả về thành công mà không ghi gì. Trạng thái lỗi nằm trong `DiskFile`, sau một mutex, nên luồng nào gọi sau cũng thấy.
- **Windows mở hai handle.** Windows tuần tự hóa thao tác trên một handle đồng bộ. Nếu dùng chung, append sẽ phải chờ fsync xong và group commit mất tác dụng.

`SimDisk` dùng cùng mô hình với đĩa giả của outbox: thao tác chưa fsync bị mất, giữ, rách theo sector 512 byte hoặc chỉ còn kích thước; tên file tách khỏi nội dung; fsync chỉ phủ những gì ghi **trước khi nó bắt đầu**.

## 3. Các lỗi trong bản cũ

Mỗi dòng được xác nhận bằng cách đưa hành vi cũ trở lại code mới: test đỏ.

| # | Lỗi | Kịch bản mất dữ liệu |
|---|---|---|
| 1 | Khôi phục coi mọi bản ghi đọc được là đã bền | ghi, kill -9 trước fsync, khởi động lại: consumer đọc được; mất điện: bản ghi biến mất, offset của nó được cấp cho bản ghi khác |
| 2 | Roll segment bỏ qua fsync lỗi của segment cũ | fsync kế tiếp chỉ chạy trên segment **mới** và thành công, nên broker ACK cả bản ghi nằm trong segment cũ chưa bền |
| 3 | Chỉ fsync thư mục khi chính process này tạo file | process tạo file rồi chết trước fsync thư mục; process sau thấy file rỗng có sẵn, ghi và ACK; mất điện: cả file mất |
| 4 | Retention xóa cả segment ở giữa | gặp segment chưa hết hạn thì bỏ qua và xóa tiếp segment sau. Timestamp do producer gửi, nên một producer lệch giờ đủ tạo lỗ trong log, **không cần mất điện** |
| 5 | Retention không fsync thư mục | xóa hai segment rồi mất điện: có thể segment cũ sống lại còn segment sau thì không, tạo lỗ |
| 6 | `offsets.dat` không fsync thư mục khi mở | kill giữa `rename` và fsync thư mục, khởi động lại báo offset mới, mất điện: offset lùi |
| 7 | Tin trường độ dài của bản ghi rách | 4 byte rác có thể nghĩa là "4 GiB", và khôi phục cấp phát đúng ngần đó |

Lỗi 4 không nằm trong danh sách nghi ngờ khi đọc code. Workload ngẫu nhiên tìm ra nó ở seed 2. Hàm `CleanExpiredSegments` hiện chưa được broker gọi, nên lỗi 4 và 5 chưa ảnh hưởng ai, nhưng sẽ xuất hiện ngay khi bật retention.

Thư mục của partition mới cũng chưa từng được fsync trong thư mục cha. `RealDisk::CreateDirs` đã sửa việc này, nhưng nó **không** nằm trong mô hình và không có test bảo vệ.

## 4. Khôi phục: vì sao phải ghi đè chính nó

```
PartitionLog(...)
  tạo thư mục, fsync thư mục cha
  đọc mọi segment, dựng index, dừng ở bản ghi rách
  segment cuối → PrepareAppend():
      cắt đuôi rách
      đọc lại từng MiB và GHI ĐÈ đúng các byte đó     ← không chỉ fsync
      fsync file, fsync thư mục
  DurableEnd = NextOffset → broker mới cho consumer đọc
```

Chỉ fsync là chưa đủ: nếu process trước chết **sau một fsync lỗi**, page cache vẫn có dữ liệu nhưng trang đã bị đánh dấu sạch, nên fsync không ghi gì. Ghi đè làm trang bẩn trở lại. Byte ghi xuống giống hệt byte cũ, nên mất điện giữa chừng không thể làm hỏng bản ghi đã bền.

Outbox giải cùng bài toán bằng cách ghi ra file mới rồi rename. Với segment tới 64 MiB, ghi đè tại chỗ đơn giản hơn và không cần thêm chỗ trống.

**Vì sao chỉ segment cuối?** Roll phải fsync segment cũ **thành công** rồi mới tạo segment mới. Do đó mọi segment trừ cái cuối đều đã bền. Bất biến này giữ cho cả khôi phục lẫn `Sync()` chỉ cần nhìn một file.

**Giá:** mỗi partition đọc và ghi lại tối đa một segment khi được mở. Đổi từ `--fsync never` sang `every` là trường hợp bất biến không đúng: các segment cũ ghi ở chế độ `never` không được làm bền lại.

## 5. Đua giữa roll và fsync đang chạy

```
thread lưu trữ                         event loop
──────────────                         ──────────
Sync(): fsync(segment A) ...
   │                                   append → A đầy → roll
   │                                     fsync(A)  chờ mutex của file A
   └─ LỖI, đánh dấu A hỏng               ...thấy A hỏng → roll thất bại, append trả lỗi
```

Nếu lỗi không được nhớ lại, fsync của roll sẽ "thành công" vì kernel đã bỏ trang bẩn. Segment B được tạo, A trở thành "không phải segment cuối", và lần khởi động sau sẽ tin A. Test `power_loss_roll_during_a_failing_fsync` dựng đúng thứ tự này bằng hai thread.

## 6. Đĩa đầy

Trước đây một lần ghi lỗi khóa segment cho tới khi khởi động lại. Giờ append trả lỗi cho producer, phần ghi dở bị cắt, và lần sau ghi tiếp được khi có chỗ trống.

Phải cắt thật, không chỉ ghi đè. Nếu bản ghi sau **ngắn hơn**, phần đuôi của bản ghi hỏng còn lại phía sau, và đó là byte do producer chọn. Một value chứa sẵn một bản ghi loopmq hợp lệ sẽ được khôi phục đọc như bản ghi thật. Test `disk_full_is_temporary_and_leaves_no_phantom_record` dựng đúng value đó. Nếu không cắt được, segment ngừng nhận ghi.

## 7. Kết quả

- 117.978 trạng thái đĩa từ hai workload ngẫu nhiên (group commit và fsync từng append), 30 seed mỗi loại, cộng các kịch bản riêng. Mỗi trạng thái còn bị cắt điện lần hai trong lúc khôi phục.
- 35/35 test trên MinGW, g++, clang + ASan + UBSan, clang + TSan; cùng seed cho cùng số trạng thái trên mọi hệ.
- 21/21 mutation bị bắt. Lần chạy đầu có 5 cái sống sót: 4 do thiếu test, 1 (lỗi 6) do đĩa giả sai: fsync một thư mục lại làm bền mọi thư mục. Sửa xong lỗi 6 vẫn lọt, vì workload chưa bao giờ kill đúng giữa `rename` và fsync thư mục.
- Hiệu năng không đổi: 16 kết nối, 16 cặp lượt đo đảo thứ tự, trung vị 4.901 → 4.807 bản ghi bền/s, trong khi các lượt dao động 3.950–5.960. Lần đo đầu cho thấy −11%, nhưng khi đó bản cũ luôn chạy trước.

**Chưa chứng minh:** đây là mô hình, không phải ổ cứng thật. fsync thư mục lỗi và việc tạo thư mục không được mô phỏng. Chế độ `--fsync never` không hứa gì khi mất điện nên không được kiểm.

```bash
cd loopmq && cmake -B build && cmake --build build --target mq_tests && ./build/mq_tests
```

## 8. Tên do client gửi lên

Hai lỗi khác lộ ra khi đọc cùng đoạn code. Chúng không liên quan tới mất điện:

| Client gửi | Trước đây |
|---|---|
| commit với group `team\|ledger` | `offsets.dat` dùng `\|` để tách cột, nên lần khởi động sau đọc lệch cột, `std::stoi` ném exception và broker **chết ở mọi lần khởi động** |
| topic `../x` | topic được ghép thẳng vào đường dẫn, nên broker ghi ra ngoài thư mục dữ liệu |

Broker không có đăng nhập, nên ai tới được cổng đều làm được cả hai. Cách sửa:

- Topic chỉ gồm `a-z A-Z 0-9 . _ -`, tối đa 249 ký tự, giống Kafka. Partition không âm. Sai thì trả `InvalidRequest`.
- Group được chứa `|` nhưng không chứa ký tự điều khiển: ký tự xuống dòng sẽ chèn được một dòng giả vào file.
- `offsets.dat` được tách cột từ **bên phải**, vì topic không thể chứa `|`. Nhờ vậy file đã ghi bởi broker cũ đọc lại được.
- Dòng hỏng bị bỏ qua kèm log lỗi. Group của dòng đó sẽ như chưa từng commit.

## Câu hỏi tự kiểm tra

1. Vì sao bỏ hết fsync mà chaos test kill -9 vẫn có thể xanh?
2. Broker khởi động lại và đọc được một bản ghi. Kể hai lý do khiến bản ghi đó có thể chưa nằm trên đĩa.
3. Vì sao ghi đè segment bằng chính nội dung của nó an toàn khi mất điện giữa chừng, còn ghi đè bằng nội dung khác thì không?
4. Bất biến nào cho phép `Sync()` chỉ fsync segment cuối? Đoạn code nào giữ bất biến đó?
5. Một producer gửi timestamp sai tạo lỗ trong log bằng cách nào? Kafka tránh ra sao?
6. Vì sao ghi đè lên phần ghi dở là đủ với outbox ([exchange 01 §9.2](../exchange/01-outbox.md#92-cách-sửa)) nhưng ở đây vẫn cần cắt?
