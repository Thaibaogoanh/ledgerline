# loopbox 08: Volume — thư mục của host trong container, và cái bẫy symlink

[Mục lục tài liệu](../README.md) · [loopbox 01](01-namespaces-pivot-root.md) · [loopbox 04](04-lifecycle.md) · [loopbox 05](05-images.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- `parse_volume` trong [cli.rs](../../loopbox/src/cli.rs);
- `mount_volume` và `check_volume_source` trong [container.rs](../../loopbox/src/container.rs).

Test: [tests/volumes.rs](../../loopbox/tests/volumes.rs), cùng `volumes` trong phần test của cli.rs.

Container của loopbox có rootfs riêng. Mọi thứ ghi vào đó, kể cả lớp ghi của image, mất khi container bị xóa. Một database như loopdb cần dữ liệu sống lâu hơn container. StatefulSet của loopkube (B4) cũng cần như vậy: `loopdb-0` bị tạo lại thì phải thấy đúng dữ liệu cũ, trên đúng node cũ.

`--volume` gắn một thư mục của host vào container. Đây là `docker run -v` và `hostPath` của Kubernetes.

## 1. Dùng thế nào

```bash
sudo loopbox run --rootfs ./rootfs --volume /srv/loopdb:/data -- loopdb-server --dir /data
sudo loopbox run --image app --volume /etc/app:/etc/app:ro -- app   # chỉ đọc
```

Luật:
- HOST và DIR đều là đường dẫn tuyệt đối, không có thành phần rỗng, `.` hay `..`;
- DIR không được là `/`, và không nằm dưới `/proc` hay `/dev`;
- hai volume không được trùng DIR;
- HOST phải là một thư mục có thật, không phải `/` của host. Luật này áp dụng cả khi HOST là symlink trỏ tới `/`, vì loopbox canonicalize đường dẫn trước khi kiểm;
- HOST cũng có thể là **một file thường** (phần 4). Thiết bị, socket hay FIFO thì bị từ chối;
- DIR chưa có trong rootfs thì loopbox tạo ra.

Mọi volume đều mount với `nosuid,nodev`: một volume không bao giờ mang vào được chương trình setuid hay file thiết bị. Thêm `:ro` thì volume chỉ đọc. Container `--read-only` vẫn ghi được vào volume không có `:ro`: rootfs chỉ đọc, dữ liệu thì không.

Volume nằm trong mount namespace riêng của container. Phía host không có mount nào, nên `delete` xóa thư mục của container mà không đụng tới dữ liệu ([loopbox 04](04-lifecycle.md) kiểm điều đó trước khi xóa), và dữ liệu còn nguyên cho container sau.

## 2. Cái bẫy: symlink trong image

Volume phải được mount **trước** `pivot_root`, khi đường dẫn của host còn nhìn thấy được. Lúc đó, DIR của container được viết dưới dạng `rootfs/DIR` trên cây thư mục **của host**.

Giả sử image có `/data -> /etc` (symlink tuyệt đối). Nếu loopbox làm ngây thơ:

```rust
fs::create_dir_all(rootfs.join("data"))?;          // đi theo symlink: /etc của HOST
bind_mount(host_dir, &rootfs.join("data"))?;        // mount đè lên /etc của host
```

thì `rootfs/data` được kernel hiểu là `/etc` **của host**. Mount đó chỉ nằm trong namespace của container, nhưng thư mục do `create_dir_all` tạo ra thì nằm thật trên đĩa của host. Còn nếu symlink trỏ vào chỗ khác trong cây mount, kết quả còn khó đoán hơn. Ai viết image, người đó quyết định loopbox tạo thư mục ở đâu trên host. runc đã dính đúng loại lỗi này: CVE-2021-30465, symlink bị tráo trong lúc runc mount.

loopbox đi từng thành phần của DIR, bắt đầu từ rootfs:
- thành phần là **symlink** (kể cả symlink hỏng): từ chối, với thông báo nói rõ là symlink;
- là thư mục: đi tiếp;
- là file: từ chối, trừ thành phần cuối của một volume file;
- chưa có: tạo bằng `mkdir` một cấp, không dùng `create_dir_all`. Thành phần cuối của volume file được tạo là một file rỗng (`O_CREAT|O_EXCL`).

Chỉ sau đó mới mount. Lúc này trong container chưa có tiến trình nào chạy, nên không ai tráo được một thành phần giữa lúc kiểm và lúc mount. Đây chính là chỗ runc bị khai thác: container khác chia sẻ volume có thể tráo symlink đúng lúc đó.

Test `symlinks_in_the_image_cannot_redirect_a_volume` thử bốn trường hợp:
- symlink tuyệt đối trỏ ra một thư mục của host, ở chính DIR và ở thư mục cha;
- symlink trỏ vào trong rootfs, cũng ở hai vị trí đó.

Cả bốn đều bị từ chối, và thư mục mà symlink trỏ tới vẫn trống.

**Một bản đầu đã sai.** Ý định ban đầu là mở HOST bằng một fd `O_PATH` trước `pivot_root`, rồi mount từ `/proc/self/fd/N` **sau** `pivot_root`, khi mọi đường dẫn chỉ còn là đường dẫn trong container. Kernel trả `EINVAL`: fd đó trỏ vào cây mount cũ, mà cây này đã bị gỡ (`MNT_DETACH`) ngay sau `pivot_root`, và không bind được từ một mount đã gỡ. runc làm được vì nó mount trước khi chuyển root, giống loopbox bây giờ.

## 3. Cờ mount

Sau khi bind, loopbox remount với `MS_BIND | MS_REMOUNT` cộng thêm `nosuid`, `nodev` (và `ro` nếu có). Một bind remount phải giữ lại các cờ mà kernel đã "khóa" trên mount gốc (ví dụ thư mục nguồn nằm trên một filesystem `noexec`). Bỏ chúng thì kernel trả `EPERM`. Vì vậy loopbox đọc cờ hiện có bằng `statvfs` rồi cộng thêm, giống cách nó làm rootfs chỉ đọc ở [loopbox 03](03-privileges-seccomp.md).

Test đọc `/proc/self/mountinfo` **từ trong container** và đòi:
- `nosuid` và `nodev` trên mọi volume;
- `rw` trên volume thường, `ro` trên volume `:ro`.

Ghi vào volume `:ro` thất bại, và file trên host không đổi.

## 4. Volume là một file

loopkube cần đặt `/etc/hosts` của pod (tên Service → địa chỉ proxy trên node, [loopkube 05](../loopkube/05-services-secrets.md)). Mount cả thư mục `/etc` của host vào thì quá nhiều. Vì vậy HOST được phép là một file thường, bind đè lên đúng một file:

```bash
sudo loopbox run --image app --volume /run/loopkube/pods/<uid>/hosts:/etc/hosts:ro -- app
```

- Các thành phần trước cái cuối phải là thư mục, đi từng cấp như phần 2, vẫn từ chối symlink.
- Thành phần cuối phải là file thường hoặc chưa có (khi đó loopbox tạo file rỗng). Là thư mục hay symlink, kể cả symlink trỏ tới một file trong image: từ chối.
- Bind mount một file giữ **inode**: host ghi đè nội dung tại chỗ (mở với `O_TRUNC` rồi ghi, không `rename`) thì container thấy ngay. Agent của loopkube dựa vào đó để cập nhật `/etc/hosts` khi có Service mới. Nếu host thay file bằng `rename`, container vẫn giữ inode cũ: đó là lý do Docker cũng ghi `/etc/hosts` tại chỗ.

## 5. Bằng chứng

| Đòi hỏi | Test |
|---|---|
| dữ liệu đi hai chiều; container sau thấy dữ liệu container trước để lại | `data_goes_both_ways_and_outlives_the_container` |
| `nosuid,nodev` luôn có; `:ro` thật sự chỉ đọc | `volumes_are_nosuid_nodev_and_read_only_on_request` |
| `--read-only` không làm volume chỉ đọc | `a_volume_stays_writable_on_a_read_only_root` |
| symlink trong image không đổi được chỗ mount | `symlinks_in_the_image_cannot_redirect_a_volume` |
| nguồn không có, là thiết bị (`/dev/null`), hay là `/` (qua symlink): từ chối trước khi chạy gì | `bad_sources_are_refused_before_anything_runs` |
| volume file: đọc được, `:ro` không ghi được, file được tạo rỗng trong rootfs; host ghi đè tại chỗ thì container đang chạy thấy | `a_file_volume_binds_one_file` |
| volume file chỉ đặt lên file: thư mục, symlink (kể cả tới file trong image), cha là file đều bị từ chối | `a_file_volume_lands_only_on_a_file` |
| `create`/`start`/`delete`: dữ liệu còn, không mount nào sót | `a_volume_survives_delete` |
| cú pháp | `cli::tests::volumes`: 15 dạng sai bị từ chối; `/process` và `/devices` không bị nhầm với `/proc` và `/dev` |

loopbox giờ có 110 test, tất cả chạy dưới root.

**Mutation testing.** 11/11 mutant bị bắt:
- không `nosuid,nodev`, bỏ qua `:ro`, đi theo symlink;
- không mount, không tạo DIR, không kiểm nguồn, chấp nhận `/` làm nguồn;
- ở CLI: cho trùng DIR, cho `/proc`, cho `..`, đọc sai `:ro`.

Bản đầu còn có một bước kiểm thêm: so `canonicalize(target)` với đường dẫn mong đợi. Bước đó không thể sai sau khi đã đi từng thành phần, nên một mutant bỏ nó đi sẽ sống. Code không thể có tác dụng thì không giữ, nên bước đó đã bị xóa.

## 6. So sánh

| | loopbox | Docker / runc |
|---|---|---|
| cú pháp | `--volume HOST:DIR[:ro]` | `-v HOST:DIR[:ro]`, `--mount type=bind,...` |
| nguồn không có | từ chối | Docker tự tạo thư mục (với `-v`), một hành vi hay gây bất ngờ |
| cờ mặc định | luôn `nosuid,nodev` | không thêm gì; bind nguyên trạng |
| symlink trong DIR | từ chối mọi symlink | đi theo symlink nhưng giữ trong rootfs (`securejoin`) |
| propagation | luôn private | chọn được `shared`, `slave`... |
| volume có tên, driver | không có | có |

loopbox chặt hơn ở hai điểm: không tạo nguồn hộ người dùng, và không chấp nhận symlink trên đường tới DIR. Cả hai đều đổi một chút tiện lợi lấy việc không bao giờ phải đoán cái gì được mount vào đâu.
