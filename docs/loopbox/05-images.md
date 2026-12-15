# loopbox 05: Image — Boxfile, layer địa chỉ theo nội dung, overlayfs

[Mục lục tài liệu](../README.md) · [loopbox 01](01-namespaces-pivot-root.md) · [loopbox 02](02-cgroups-v2.md) · [loopbox 03](03-privileges-seccomp.md) · [loopbox 04](04-lifecycle.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [sha256.rs](../../loopbox/src/sha256.rs), [tar.rs](../../loopbox/src/tar.rs), [boxfile.rs](../../loopbox/src/boxfile.rs), [image.rs](../../loopbox/src/image.rs), phần `prepare` và `setup` trong [container.rs](../../loopbox/src/container.rs); test [images.rs](../../loopbox/tests/images.rs).

Tới bài 04, muốn chạy container thì phải tự dựng sẵn một thư mục rootfs rồi trỏ `--rootfs` vào. Việc này có ba vấn đề:
- không có cách nào gửi rootfs sang máy khác mà chắc chắn bên kia nhận đúng từng byte;
- mỗi container ghi thẳng vào rootfs dùng chung, nên container này làm bẩn container sau;
- hai rootfs gần giống nhau vẫn tốn gấp đôi đĩa.

Docker giải cả ba bằng **image**: các layer chỉ đọc, đặt tên theo hash nội dung, và một lớp ghi riêng cho từng container nằm trên cùng. Bài này làm đúng phần đó, vẫn không dùng thư viện nào. SHA-256 và tar đều viết tay.

## 1. Dùng thế nào

```bash
cat > Boxfile <<'EOF'
FROM scratch
COPY bin /bin/
ENV GREETING=hello
USER 1000
WORKDIR /srv/app
ENTRYPOINT ["sh", "-c", "echo $GREETING from $(pwd)"]
EOF
sudo loopbox build -t app .                 # in ra sha256:... của manifest
sudo loopbox images                         # app   sha256:...
sudo loopbox run --image app                # hello from /srv/app
sudo loopbox run --image app --user 0 -- id -u   # cờ dòng lệnh thắng image
sudo loopbox create --name web --image app  # vòng đời ở bài 04 dùng được image luôn
sudo loopbox import -t base rootfs.tar      # một file tar → image một layer
```

Kho image mặc định là `/var/lib/loopbox`, đổi bằng `--store DIR` đặt trước lệnh.

## 2. Boxfile

| Lệnh | Ý nghĩa |
|---|---|
| `FROM scratch \| TAG \| sha256:…` | Bắt buộc, đúng một lần, đứng đầu |
| `COPY SRC... DEST` | Mỗi `COPY` thành **một layer**. Theo đúng luật của Docker: thư mục thì chép phần bên trong vào `DEST`; file thì thành chính `DEST`, hoặc nằm **trong** `DEST` nếu `DEST` kết thúc bằng `/` hay có nhiều nguồn |
| `ENV KEY=VALUE` | Cùng KEY thì giá trị sau đè giá trị trước |
| `USER UID[:GID]` | Chỉ nhận số, không tra `/etc/passwd` (xem giới hạn) |
| `WORKDIR /path` | Phải là đường dẫn tuyệt đối. Build tạo thêm một layer nhỏ chứa thư mục đó, để nó chắc chắn tồn tại khi container khởi động |
| `ENTRYPOINT ["prog", "arg"]` | Chỉ nhận dạng mảng chuỗi JSON, không qua shell |

**Không có `RUN`, và đó là lựa chọn có chủ đích.** Build không chạy lệnh nào cả, nên:
- không cần container, không cần mạng, không cần root để quyết định nội dung;
- đầu ra chỉ phụ thuộc vào các file trong context;
- và đó là điều kiện cần để build tái lập được.

Dockerfile có `RUN apt-get install`, nên hai lần build cách nhau một ngày cho ra hai image khác nhau. Bazel `rules_oci`, `ko` (Go) và Jib (Java) đều bỏ `RUN` vì cùng lý do. Các thành phần của Ledgerline đều là binary tĩnh, nên không cần `RUN`.

Nguồn của `COPY` phải là đường dẫn tương đối, không có `..`. Sau khi resolve symlink, nó vẫn phải nằm trong context; Docker cũng chặn đúng chỗ này. Bên dưới nguồn, symlink được chép thành symlink chứ không bị đi theo, nên một symlink trỏ ra `/etc` không kéo được file của host vào image.

## 3. Kho image

```text
/var/lib/loopbox/                 0700, của root
  blobs/sha256/<hex>              layer (tar) và manifest, tên = hash nội dung
  layers/<hex>/                   layer đã giải nén, dùng chung chỉ đọc
  tags/<tên>                      "sha256:<hash của manifest>"
  empty/                          lớp dưới cho image không có layer nào
  run/<tên>/                      upper, work, merged của `loopbox run`
```

Manifest là văn bản, mỗi dòng một khóa:

```text
loopbox-image 1
layer sha256:9f2c…        # dưới cùng trước
layer sha256:41aa…
env GREETING=hello
user 1000
workdir /srv/app
entrypoint sh
entrypoint -c
entrypoint echo $GREETING from $(pwd)
```

Kế hoạch ban đầu ghi manifest là JSON. Tôi đổi sang định dạng dòng vì loopbox không có dependency, và một parser JSON viết tay đủ chặt cho dữ liệu thù địch sẽ dài hơn cả phần còn lại của file này. Định dạng dòng chỉ cần `split_once(' ')`, khóa lạ thì bị từ chối. Cái giá là không tương thích với OCI (xem mục 10).

Giá trị nào chứa xuống dòng thì bị từ chối ngay lúc build, nên không ai chèn được dòng `layer` giả qua một biến `ENV`. Unit test có thử đúng trường hợp `"a\nlayer x"`.

Ghi blob: ghi vào file tạm (`create_new`, mode 0600), `fsync`, rồi `rename`. Blob vì thế hoặc nguyên vẹn hoặc không tồn tại, không bao giờ dở dang. Tag cũng đổi bằng `rename`.

## 4. Hash được kiểm mỗi lần dùng, không chỉ lúc lưu

Đây là điểm quan trọng nhất của bài. Một chuỗi tin cậy:

```text
tag "app"  ──▶  sha256:M  ──▶  blob M phải băm ra đúng M  ──▶  manifest
manifest   ──▶  layer sha256:L1, L2  ──▶  blob L1, L2 phải băm ra đúng L1, L2  ──▶  overlay
```

Mỗi lần `run` hay `create` đều băm lại manifest và **từng layer** trước khi mount. Lật một bit bất kỳ trên đĩa thì:
- trong layer: báo `blob sha256:… is corrupt: its content hashes to sha256:…`, mã 125, container không chạy;
- trong manifest (ví dụ ai đó sửa để trỏ sang layer của image khác): manifest không còn khớp hash mà tag ghi, nên cũng bị từ chối.

Thư mục đã giải nén trong `layers/` thì được **tin**. Nó chỉ root ghi được và chỉ được tạo ra từ một blob vừa kiểm xong. Kiểm lại cả cây thư mục mỗi lần chạy sẽ quá đắt. Docker và containerd cũng tin snapshot đã giải nén như vậy. Đây là giới hạn có ghi rõ ở mục 9.

Giải nén cũng nguyên khối: làm trong `layers/<hex>.partial-<pid>` rồi `rename`. Nếu hai loopbox giải nén cùng một layer một lúc, bên thua `rename` sẽ xóa bản của mình và dùng bản của bên thắng.

SHA-256 tự viết theo FIPS 180-4, có test với các vector chuẩn và test băm theo luồng với đủ kiểu cắt khúc (1, 55, 56, 63, 64, 65 byte…), là những chỗ hay sai ở phần padding.

## 5. Tar chuẩn tắc: cùng file thì cùng byte

Build tái lập được tức là: cùng context thì ra **cùng hash**, bất kể máy nào, giờ nào, umask nào. tar thông thường không làm được điều này vì nó ghi:
- `mtime` (giờ sửa file);
- uid/gid và tên chủ sở hữu;
- quyền đầy đủ;
- thứ tự file theo thứ tự `readdir` trả về, tùy filesystem.

`tar::write` của loopbox xóa hết các biến số đó:

| Trường | Giá trị ghi |
|---|---|
| Thứ tự | Sắp theo đường dẫn |
| uid / gid | 0 / 0, không ghi tên |
| mtime | 0 |
| mode | thư mục `0755`; file có bit chạy `0755`, không có `0644`; symlink `0777` |

Test `builds_are_reproducible` chứng minh:
- build hai lần cùng kho → cùng digest;
- kho khác, đổi `mtime` của busybox về năm 1970 và đổi quyền thành `0700` → **vẫn cùng digest**;
- thêm một byte vào một file → digest đổi, và chỉ layer chứa file đó đổi. Layer `bin` vẫn giống hệt nên được dùng chung trên đĩa.

## 6. Đọc tar như đọc dữ liệu thù địch

Layer sẽ được giải nén **bằng root**, nên một file tar là đầu vào không đáng tin. Lịch sử lỗi giải nén archive rất dài, ví dụ Zip Slip (Snyk công bố năm 2018, ảnh hưởng hàng nghìn dự án) và CVE-2018-15664 (`docker cp` đua symlink để ghi ra ngoài container). `tar::read` từ chối:
- mọi loại entry trừ file, thư mục, symlink. Thiết bị (`3`, `4`), FIFO, hard link (`1`), extension của GNU hay pax đều bị loại. Hard link là con đường cổ điển để trỏ tới `/etc/passwd` của host;
- đường dẫn tuyệt đối, có `..`, có `.`, có thành phần rỗng hay chứa NUL;
- sai checksum header, sai magic `ustar`;
- một đường dẫn xuất hiện hai lần, dữ liệu bị cắt cụt, rác sau dấu kết thúc archive.

Còn một kiểu tấn công mà đọc từng header **không thể** phát hiện được:

```text
evil        -> /etc          (symlink, hoàn toàn hợp lệ)
evil/passwd                  (file, đường dẫn tương đối, không có ..)
```

Từng entry đều sạch, nhưng giải nén ngây thơ sẽ ghi đè `/etc/passwd` của host. `image::unpack` chặn ở lúc ghi:
- mỗi thư mục trên đường tới entry phải là **thư mục thật**, kiểm bằng `symlink_metadata` nên không đi theo symlink;
- file được mở bằng `create_new` (`O_CREAT|O_EXCL`): tên đã tồn tại, kể cả là symlink, thì thất bại chứ không ghi xuyên qua.

`import` giải nén ngay lúc nhập, nên tar độc bị từ chối **trước khi** được gắn tag. Test `hostile_archives_are_refused_at_import` thử năm kiểu tấn công: symlink rồi ghi xuyên qua, `..`, đường dẫn tuyệt đối, thiết bị, hard link tới `/etc/passwd`. Kết quả:
- cả năm đều bị từ chối với đúng lý do;
- thư mục mồi trên host vẫn trống;
- `loopbox images` không có tag nào.

## 7. overlayfs, mount trong namespace của container

```text
merged/   ← rootfs container nhìn thấy
  ├─ upper/    ghi của container này (riêng, mất khi xóa)
  ├─ layer L2  chỉ đọc, dùng chung
  └─ layer L1  chỉ đọc, dùng chung
```

`lowerdir=L2:L1` (layer trên cùng đứng trước), `upperdir=upper`, `workdir=work`. Đọc thì overlayfs tìm từ trên xuống; ghi một file của layer dưới thì nó được chép lên `upper` trước (copy-up), nên layer dùng chung không bao giờ bị sửa.

**Mount ở đâu là quyết định quan trọng.** loopbox mount overlay **bên trong mount namespace của init**, trong `setup()`, ngay sau khi `/` được đặt thành private và trước `pivot_root`. Nhờ đó:
- host không bao giờ thấy mount này, nên không có mount nào phải gỡ, cũng không có mount nào bị bỏ sót khi loopbox chết bất ngờ;
- namespace chết thì kernel tự gỡ mount;
- sau đó `run/<tên>/` trên host chỉ còn là thư mục thường, `remove_tree_safely` của bài 04 xóa được an toàn.

Docker làm ngược lại: `dockerd` mount overlay ở namespace của host, dưới `/var/lib/docker/overlay2/<id>/merged`. Vì vậy Docker phải tự dọn các mount này, và lỗi "device or resource busy" khi xóa container là lỗi quen thuộc của nó.

Tùy chọn của overlayfs ngăn cách bằng `,` và `:` mà không có cách escape đáng tin, nên đường dẫn nào chứa `,`, `:` hay `\` đều bị từ chối, thay vì để kernel hiểu sai.

## 8. Thiết lập của image và cờ dòng lệnh

| Image có | Cờ dòng lệnh | Kết quả |
|---|---|---|
| `ENV A=1` | `--env A=2` | `A=2`: env của image đứng trước, `--env` nối sau nên thắng |
| `USER 1000` | không có | chạy uid 1000 |
| `USER 1000` | `--user 0` | chạy uid 0 |
| `WORKDIR /srv/app` | `--cwd /tmp` | `/tmp` |
| `ENTRYPOINT [...]` | có COMMAND | COMMAND thay hẳn ENTRYPOINT |

Để biết người dùng **có** gõ `--user` hay `--cwd` không (khác với gõ đúng giá trị mặc định), `RunSpec` có hai cờ `user_given` và `cwd_given`. Thiếu chúng thì `--user 0` sẽ không thắng được `USER 1000`, vì 0 trùng với giá trị mặc định. Mutant "image USER beats --user" kiểm đúng chỗ này.

Manifest đã qua kiểm hash, nhưng byte đúng hash vẫn có thể lạ: trước khi tới `execve`, mọi đối số, biến môi trường và thư mục làm việc đều được kiểm không chứa NUL.

## 9. Bằng chứng

**5 test tích hợp** chạy bằng root ([tests/images.rs](../../loopbox/tests/images.rs)) và **13 unit test mới**: SHA-256 (vector FIPS, băm theo luồng, định dạng digest), tar (round-trip chuẩn tắc, từ chối từng kiểu entry xấu, checksum, đường dẫn dài tách prefix), Boxfile (mọi lệnh, 18 Boxfile sai, manifest round-trip và chặt chẽ, ENV đè theo khóa) và parse CLI. Toàn bộ loopbox giờ có **79 test**.

| Test | Chứng minh |
|---|---|
| `builds_are_reproducible` | Mục 5 |
| `runs_an_image_with_its_settings_on_a_private_layer` | ENV/WORKDIR/ENTRYPOINT của image được dùng; `--env`, `--user`, `--cwd`, COMMAND thắng image; `USER 1000` áp dụng và `--user 0` vẫn thắng; container ghi vào `upper` riêng, layer dùng chung không đổi, container sau không thấy file của container trước; thư mục `run/<tên>` bị xóa khi xong |
| `a_flipped_bit_is_refused` | Lật một bit trong layer → mã 125, thông báo nêu đúng layer; sửa manifest → bị từ chối |
| `hostile_archives_are_refused_at_import` | Mục 6 |
| `create_runs_an_image_and_delete_removes_its_layer` | `create --image` → `start` → `wait` 0; `delete` xóa cả lớp ghi riêng |

Test dùng busybox của máy (`busybox-static`) làm nội dung image. Đóng gói binary loopdb tĩnh thành image để dành cho mốc C1.

**Mutation testing:** 16 mutant mới cho A4, chạy cùng 67 mutant của các bài trước, mỗi mutant build lại từ thư mục target rỗng. Kết quả **83/83 bị bắt**. Ví dụ: bỏ kiểm hash của manifest hoặc của layer, cho giải nén đi theo symlink, nhận `..`, nhận thiết bị hay hard link, bỏ checksum header, không chuẩn hóa mode, không sắp xếp entry, để image thắng `--env` hoặc `--user`, bỏ qua `USER`/`WORKDIR` của image, để lại thư mục `run/`, vẫn gắn tag cho tar độc.

Hai điều tìm được nhờ chạy mutant:
- **Một lỗ hổng test.** Lần đầu, mutant *"layer hash not checked"* sống sót. Test lật bit **trước** lần chạy đầu, khi layer chưa được giải nén, nên lỗi bị bắt ở bước giải nén chứ không phải ở bước kiểm hash mỗi lần dùng. Nói cách khác, chưa test nào chứng minh khẳng định ở mục 4. Test giờ chạy image một lần, **rồi** mới lật bit.
- **Một lỗi của chính runner:** xem mục 9 của [bài 04](04-lifecycle.md). Cargo 1.100 đổi chỗ để fingerprint, nên runner đã chạy binary cũ cho vài mutant. Giờ mỗi mutant được build sạch.

## 10. So với Docker và OCI

| | loopbox A4 | Docker / OCI |
|---|---|---|
| Định danh | SHA-256 của manifest và của từng layer | Như vậy, cộng thêm config blob và index đa kiến trúc |
| Định dạng layer | ustar chuẩn tắc, không nén | tar (thường gzip hoặc zstd), mtime và chủ sở hữu giữ nguyên |
| Build tái lập | Có, theo cấu trúc (không có `RUN`) | Không mặc định; cần `SOURCE_DATE_EPOCH` và BuildKit, mà vẫn bị `RUN` phá |
| Kiểm hash | Mỗi lần chạy, mọi layer | Lúc pull; sau đó tin snapshot đã giải nén |
| Xóa file của layer dưới | Không có (chưa có whiteout) | Whiteout `.wh.<tên>` và opaque dir |
| Mount overlay | Trong namespace của container | Ở namespace của host, dưới `/var/lib/docker` |
| Registry, push/pull | Không | Có (OCI Distribution) |

## 11. Giới hạn

1. **Không có `RUN`.** Image chỉ ghép được từ file có sẵn. Với Ledgerline thế là đủ, vì mọi thành phần đều build ra binary tĩnh bên ngoài.
2. **Không có whiteout**: layer trên không xóa được file của layer dưới, chỉ thêm hoặc đè.
3. **Không đọc tar ngoài tập con của loopbox**: không pax, không GNU long name, không hard link. Phần lớn tar của Docker Hub dùng các thứ này, nên `import` sẽ từ chối chúng. Đó là đánh đổi chủ ý để parser nhỏ và chặt.
4. **Thư mục đã giải nén được tin** (mục 4). Ai có root trên host sửa được `layers/` thì cũng làm được mọi thứ khác.
5. **`USER` chỉ nhận số**; không có `/etc/passwd` nào để tra lúc build.
6. **Chưa có dọn rác**: blob và layer không còn tag nào trỏ tới vẫn nằm lại trên đĩa.
7. **Không có registry**: chuyển image giữa hai máy hiện phải chép kho bằng tay. loopkube ở mốc B2 sẽ cần một cách phân phối image tới node.
