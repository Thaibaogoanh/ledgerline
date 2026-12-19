# loopkube 05: Service và Secret — proxy trên node, `/etc/hosts`, và một bí mật không rời khỏi bộ nhớ

[Mục lục tài liệu](../README.md) · [loopkube 04](04-controllers.md) · [loopbox 08 (volume file)](../loopbox/08-volumes.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- kiểu dữ liệu: [service.go](../../loopkube/internal/api/service.go) (`ServiceSpec`, `EndpointsSpec`, `ValidSecretData`), trường `secret` của `PodVolume` trong [workload.go](../../loopkube/internal/api/workload.go);
- port duy nhất, kiểm Secret: `portFree`, `validateObject` trong [store.go](../../loopkube/internal/store/store.go);
- endpoints controller: [endpoints.go](../../loopkube/internal/controller/endpoints.go);
- proxy trên node: [proxy.go](../../loopkube/internal/proxy/proxy.go), chạy trong agent (`--service-proxy`);
- file của pod (`/etc/hosts`, secret): [podfiles.go](../../loopkube/internal/agent/podfiles.go), [podroot_linux.go](../../loopkube/internal/agent/podroot_linux.go);
- node chỉ đọc secret của pod mình: `nodeMayReadSecret` trong [server.go](../../loopkube/internal/apiserver/server.go).

Test:
- [proxy_test.go](../../loopkube/internal/proxy/proxy_test.go);
- `TestEndpointsFollowReadyPods`, `TestEndpointsOfAnOlderServiceAreTakenOver` trong [controller_test.go](../../loopkube/internal/controller/controller_test.go);
- `TestHostsFile`, `TestSecretVolumes`, `TestSecretsNeedTmpfs`, `TestNodeReadsOnlyItsPodsSecrets` trong [agent_test.go](../../loopkube/internal/agent/agent_test.go);
- `TestServicePortsAreUnique`, `TestPodSpecIsValidated` trong [store_test.go](../../loopkube/internal/store/store_test.go);
- `TestServicesOnLoopbox` trong [services_test.go](../../loopkube/cmd/loopkube-agent/services_test.go): loopbox thật, mạng bridge, trong một network namespace riêng.

Tới B4, pod có IP nhưng IP đổi mỗi lần pod được tạo lại, và không ai biết pod nào đang Ready. B5 thêm hai thứ:
- **Service:** một tên và một cổng cố định cho các pod Ready mà selector chọn;
- **Secret:** mật khẩu, khóa, đưa vào pod mà không đi qua tham số dòng lệnh, biến môi trường, log hay đĩa.

## 1. Dùng thế nào

```json
{"metadata": {"name": "web"},
 "spec": {"selector": {"app": "web"}, "port": 80, "targetPort": 8080}}
```

Pod trên node gọi `http://web/` (hoặc `web.default`):
1. `/etc/hosts` của pod nói `web` là `10.88.0.1`, gateway của bridge loopbox trên node;
2. proxy của node nghe ở `10.88.0.1:80`, chọn lần lượt một pod Ready của service trên node đó, và chuyển kết nối tới `<IP pod>:8080`.

Một Secret, và một pod dùng nó:

```json
{"metadata": {"name": "db-creds"}, "data": {"password": "..."}}
```
```json
{"metadata": {"name": "worker"},
 "spec": {"image": "ledger",
          "volumes": [{"name": "creds", "mountPath": "/run/secrets/db", "secret": "db-creds"}]}}
```

Trong pod có file `/run/secrets/db/password`, chỉ đọc. Trên node, file nằm ở `<pod-root>/<container>/secrets/creds/password`. `--pod-root` mặc định là `/run/loopkube/pods`, một tmpfs.

```bash
loopkube-agent ... --net bridge --pod-root /run/loopkube/pods --service-ip 10.88.0.1   # proxy bật sẵn
```

Luật API server kiểm:
- **Service:** phải có selector; `port` 1–65535; `targetPort` bỏ trống thì bằng `port`. `port` là **duy nhất trong cụm**, vì mọi service dùng chung một IP trên mỗi node (phần 3).
- **Endpoints:** IPv4, port hợp lệ, xếp theo tên pod.
- **Secret:** khóa chỉ gồm chữ, số, `-`, `_`, `.`, không bắt đầu bằng `..`, vì khóa sẽ thành tên file. Lỗi không bao giờ trích giá trị. Loại object khác không được có `data`.
- **Pod:** không volume nào được chiếm `/etc/hosts`; tên secret phải là tên hợp lệ.

## 2. Endpoints: ai đang nhận việc

Endpoints controller chạy trong controller manager. Với mỗi Service, nó giữ một object Endpoints **cùng tên**, owner là Service, liệt kê các pod:
- cùng namespace, nhãn khớp selector;
- đã bind vào node, chưa kết thúc;
- `Ready`, và đã có IP.

Mỗi địa chỉ ghi `ip`, `port` (là `targetPort`), `pod`, `node`.
- Một pod hết Ready thì rời danh sách ở vòng kế tiếp. Vòng chạy ngay khi pod đổi, vì controller chờ trên watch của pods.
- Service bị xóa thì Endpoints bị garbage collection xóa, sau khi đọc lại Service theo uid.
- Endpoints còn sót của một Service cũ cùng tên (khác uid) được viết lại và nhận owner mới, không dùng lại nguyên trạng.

## 3. Proxy trên node

Mỗi agent chạy một proxy (internal/proxy), làm đúng việc của kube-proxy đời đầu ở chế độ *userspace*:
- **Nghe:** mỗi Service một socket ở `<service-ip>:<port>`.
- **Chuyển:** mỗi kết nối TCP sang endpoint kế tiếp theo vòng tròn, rồi chép byte hai chiều. Half-close được chuyển tiếp, nên giao thức kiểu "gửi xong, đóng chiều ghi, đọc trả lời" vẫn đúng (`TestSpliceKeepsHalfClose`).
- **Endpoint không trả lời:** thử cái kế tiếp, không trả lỗi cho người gọi.
- **Không còn endpoint nào:** đóng kết nối ngay. Người gọi thấy bị từ chối, không bị treo.
- **Cập nhật:** proxy chờ trên watch của Endpoints. Danh sách mới được đổi nguyên khối (atomic pointer), nên kết nối mới dùng danh sách mới ngay, còn kết nối đang chạy thì để yên.
- **Service bị xóa:** đóng socket.
- **Bridge chưa có:** `10.88.0.1` chưa tồn tại trước pod đầu tiên chạy mạng bridge. Proxy thử lại mỗi vòng và chỉ ghi log lỗi một lần.

**Vì sao chỉ endpoint trên node mình.** Mọi node của loopbox đặt pod vào cùng subnet `10.88.0.0/16`, và giữa các node không có route. Một pod ở node khác vì thế không tới được từ đây, nên proxy bỏ qua địa chỉ có `node` khác. Kubernetes giải quyết bằng CNI: mỗi node một dải IP pod riêng, cộng route hoặc overlay. loopkube chưa có phần đó. Hệ quả: một service chỉ phục vụ các pod Ready **trên cùng node** với người gọi. Kubernetes có đúng chế độ này dưới tên `internalTrafficPolicy: Local`. Ledgerline ở C1 chạy trên một node, nên đủ dùng.

**Vì sao port phải duy nhất.** Mọi Service nghe trên cùng `10.88.0.1`. Kubernetes cấp mỗi Service một ClusterIP riêng, nên hai Service có thể cùng cổng 80. loopkube muốn có ClusterIP thì phải thêm địa chỉ vào interface của host cho mỗi Service, hoặc dùng NAT. Cả hai đều là sửa mạng của host, đúng loại việc dự án tránh. API server kiểm port trong **chính giao dịch ghi** (`portFree`), giống `Bind` ở B3: tám lệnh tạo cùng lúc trên cổng 9000 thì đúng một thắng (`TestServicePortsAreUnique`).

## 4. `/etc/hosts`

Agent ghi cho mỗi pod một file `hosts`:

```
127.0.0.1	localhost
::1	localhost
10.88.0.1	db db.default
10.88.0.1	web web.default
```

Agent bind file đó vào `/etc/hosts` của container, chỉ đọc. Muốn vậy, loopbox phải mount được **một file**. Tính năng này được thêm ở mốc B5a ([loopbox 08](../loopbox/08-volumes.md), phần 4). Khi có Service mới, agent ghi lại file **tại chỗ**: mở với `O_TRUNC` rồi ghi, không `rename`. Bind mount giữ inode, nên container thấy ngay (`TestHostsFile` kiểm inode không đổi). Docker ghi `/etc/hosts` cũng theo cách đó.

busybox tĩnh trong image test tự đọc `/etc/hosts` (đã thử trong chroot: tên có trong file thì ra IP, tên lạ thì `bad address`). Vì vậy `wget http://web/` chạy được mà không cần DNS.

Pod cũng có hostname là **tên pod** (`--hostname`, cắt còn 63 ký tự), như Kubernetes. Pod web trong test trả về hostname của mình, nên test biết pod nào đã trả lời.

## 5. Secret: đường đi của một giá trị bí mật

1. **API server.** Giá trị nằm trong `data` của object Secret, lưu trong loopdb của control plane. Như etcd của Kubernetes khi chưa bật encryption at rest, database đó phải được bảo vệ như chính secret. Lỗi kiểm tra chỉ nói tên khóa, không bao giờ trích giá trị.
2. **Ai đọc được.**
   - Admin đọc được.
   - Controller không đọc được (B4).
   - Node chỉ `get` được secret mà **một pod đang bind vào chính node đó** dùng, trong cùng namespace. Node không được `list` hay `watch` secret. Hỏi một secret không có, hay có mà không được phép, đều nhận `403` như nhau, nên token của node không dùng để dò tên được.
   - Đây là luật Node authorizer của Kubernetes. Lộ token của một node thì lộ secret của các pod trên node đó, không phải mọi secret trong cụm.
3. **Agent ghi ra file.** Agent chỉ ghi vào `--pod-root`, và **từ chối** nếu đó không phải tmpfs (`statfs`, magic `0x01021994`). Vì vậy giá trị không bao giờ chạm đĩa, nơi nó sẽ sống lâu hơn pod.
   - Thư mục `<pod-root>` và `<pod-root>/<container>` có quyền 0700. File là 0444, trong thư mục 0755 được mount chỉ đọc.
   - Mỗi lần khởi động container, thư mục secret được ghi mới hoàn toàn, nên khóa đã bị xóa khỏi Secret cũng biến mất.
4. **Vào container.** loopbox chỉ nhận **đường dẫn** (`--volume <dir>:/run/secrets/db:ro`). Giá trị không bao giờ là một tham số dòng lệnh hay một biến môi trường, hai chỗ mà `ps` hay `/proc/<pid>/environ` đọc được.
5. **Dọn dẹp.** Container mất thì thư mục `<pod-root>/<container>` bị xóa. Agent chỉ xóa những tên đúng dạng `lk-<uid>`.
   - Hai agent không được dùng chung một pod root, vì mỗi agent xóa những thư mục không thuộc container của mình. Agent giữ `flock` trên `<pod-root>/.lock` suốt đời, nên agent thứ hai bị từ chối ngay.
   - Lỗi này đã xảy ra thật trong lúc viết test: hai agent cùng dùng `/run/loopkube/pods` xóa thư mục của nhau, container không khởi động được. Từ đó mới có khóa.

Pod dùng secret chưa tồn tại thì chờ, với status nói rõ secret nào thiếu, và khởi động khi secret được tạo (`TestSecretVolumes`).

## 6. Bằng chứng

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| pod hết Ready → proxy ngừng gửi tới pod đó trong vòng một chu kỳ probe | `TestServicesOnLoopbox` (loopbox thật, bridge, 4 lần chạy) | readiness probe chu kỳ 1 s. Xóa `/tmp/ready` trong một pod web → pod hết Ready sau 418–945 ms → câu trả lời cuối cùng từ pod đó đến **37–332 ms** sau khi hết Ready. Pod kia vẫn trả lời (hơn 120 lần trong 3 s sau đó) |
| tìm giá trị secret trong mọi file log và `/proc/*/cmdline` → không thấy | cùng test | giá trị ngẫu nhiên 128 bit. Quét `cmdline` **và** `environ` của mọi tiến trình (42), log của agent, mọi file trong state root và log của loopbox, image store, pod root trừ chính thư mục secret: không thấy ở đâu. Trong pod, `cat` đọc đúng giá trị; ghi vào thì thất bại; thư mục nằm trên tmpfs; pod bị xóa thì thư mục mất |

Cũng trong test đó:
- **Chia đều:** 20 request qua `10.88.0.1:80` thì mỗi pod web nhận đúng 10.
- **Gọi bằng tên:** từ trong một pod, `wget http://web/` trả về tên một pod web; `/etc/hosts` của pod có dòng `10.88.0.1 web web.default`.

Mạng bridge tạo `loopbr0` và các cặp veth. Vì vậy test **chỉ chạy trong một network namespace riêng** (`unshare -n`), và tự kiểm điều đó bằng cách so `/proc/self/ns/net` với `/proc/1/ns/net`. Ở namespace của máy thì test bỏ qua, hoặc thất bại nếu CI đòi chạy. CI và WSL đều kiểm sau mỗi lần chạy rằng host không có `loopbr0`, không sót cgroup, tiến trình, hay thư mục.

Thêm vào đó:
- `TestProxyForwardsToLocalEndpointsInTurn`:
  - đúng 10/10 giữa hai backend; endpoint ở node khác không bao giờ được dùng;
  - bỏ một endpoint thì nó nhận request cuối cùng 15 ms sau đó, rồi không thêm kết nối nào;
  - backend chết thì kết nối sang cái còn lại; không còn endpoint thì kết nối bị đóng ngay;
  - Service bị xóa thì cổng đóng.
- `TestProxyIgnoresEndpointsOfAnotherService`: Endpoints có owner là uid khác không được dùng.
- `TestEndpointsFollowReadyPods`:
  - chỉ pod khớp nhãn, đã bind, Ready, có IP, chưa kết thúc, cùng namespace;
  - hết Ready rồi Ready lại; mất IP; kết thúc;
  - Service bị xóa thì Endpoints bị xóa; tạo lại cùng tên với selector khác thì có Endpoints mới, owner mới.
- `TestServicePortsAreUnique`: trùng port khi tạo hay khi sửa đều `409`; tám lệnh tạo đua nhau thì một thắng; xóa thì trả port.
- `TestNodeReadsOnlyItsPodsSecrets`: secret của pod mình thì đọc được; của node khác, không ai dùng, không tồn tại, hay khác namespace thì `403`; `list` thì `403`; pod bị xóa thì mất quyền.
- `TestSecretsNeedTmpfs`: pod root không phải tmpfs thì pod có secret không chạy, pod không có secret vẫn chạy.
- `TestPodRootIsLockedAndMustBeTmpfsForSecrets` (Linux): agent thứ hai không lấy được pod root; `/dev/shm` là tmpfs, `/proc` thì không.

**Mutation testing.** Runner của B1–B4 có thêm 55 mutant cho B5:
- api: selector tùy chọn, port 0, mất mặc định `targetPort`, selector bỏ qua giá trị nhãn, endpoints nhận IPv6 hay không xếp thứ tự, khóa secret nhận mọi ký tự hay `..`, không giữ `/etc/hosts`, không kiểm tên secret của volume;
- store: không kiểm `data` của Secret, cho `data` ở loại khác, không kiểm port khi tạo hay khi sửa, port va với chính nó, không kiểm spec của Service hay Endpoints;
- quyền: node `list` secret, node ghi Service, controller ghi Service, bỏ kiểm secret theo pod của node, secret của pod node khác, mọi secret của một pod;
- endpoints controller: bỏ selector, nhận pod chưa bind, chưa Ready, chưa có IP, dùng `port` thay `targetPort`, xếp ngược, không so owner, giữ owner cũ, lấy pod namespace khác, không thu dọn khi Service mất;
- proxy: dùng endpoint node khác, dùng Endpoints của Service khác, không vòng tròn, không chuyển sang endpoint kế tiếp, giữ socket của Service đã xóa, không cập nhật danh sách, mất half-close;
- agent: không mount `/etc/hosts`, `/etc/hosts` ghi được, volume secret ghi được, ghi secret lên đĩa, giữ khóa cũ của secret, `/etc/hosts` lấy Service mọi namespace, thay file thay vì ghi tại chỗ, không cập nhật `/etc/hosts`, không dọn thư mục pod, dọn cả thư mục không phải của pod, dọn thư mục của container chưa xóa được, không đặt hostname, không truyền `--hostname`, không cắt hostname.

Lần chạy đầu: 46 bị bắt, 8 sống, 1 viết sai. Bảy mutant sống chỉ ra test còn thiếu hay quá lỏng:
- Service không có `targetPort`;
- Endpoints cũ có cùng nội dung, chỉ khác owner; thêm kiểm "viết lại tại chỗ" (uid của Endpoints không đổi), vì nếu không, garbage collection xóa rồi tạo lại cũng cho cùng kết quả;
- pod namespace khác phải đủ mọi điều kiện khác (bind, Ready, có IP), không thì điều kiện khác đã loại nó;
- `/etc/hosts` bị thay bằng file mới: so inode không bắt được, vì filesystem dùng lại ngay số inode vừa giải phóng. Test giữ file mở như bind mount giữ nó, rồi đòi nội dung mới hiện qua chính handle đó;
- thư mục không phải của pod trong pod root;
- thư mục của container chưa xóa được (`TestPodDirectoryOutlivesItsContainerOnly`).

Mutant thứ tám ("nhận pod đã kết thúc") sống vì điều kiện đó thừa: `ready` đòi phase Running, nên pod đã kết thúc không bao giờ Ready. Điều kiện thừa đã bị xóa khỏi code. Kết quả là **54/54**.

## 7. So với Kubernetes

| | loopkube | Kubernetes |
|---|---|---|
| địa chỉ của Service | một IP chung (`10.88.0.1`) cho mọi Service trên node, port duy nhất trong cụm | mỗi Service một ClusterIP ảo |
| chuyển gói | proxy userspace: mỗi kết nối đi qua tiến trình agent | iptables hoặc IPVS (kernel chuyển, không chép qua userspace); eBPF với Cilium |
| tìm Service | `/etc/hosts` do agent ghi, cập nhật tại chỗ | DNS của cụm (CoreDNS); biến môi trường `<SVC>_SERVICE_HOST` |
| endpoint ở node khác | không dùng: chưa có route giữa các node | dùng được nhờ CNI |
| Endpoints | một object mỗi Service | EndpointSlice, tối đa 100 địa chỉ mỗi slice |
| Secret trong pod | file trên tmpfs, chỉ đọc | giống vậy (tmpfs), thêm cách đưa vào biến môi trường |
| ai đọc được Secret | admin; node chỉ secret của pod trên nó; controller không | RBAC; Node authorizer với luật giống loopkube |
| mã hóa khi lưu | không: loopdb phải được bảo vệ như secret | tùy chọn `EncryptionConfiguration`, KMS |

Kubernetes bỏ proxy userspace từ lâu, vì chép mọi byte qua một tiến trình thì chậm. loopkube giữ cách này vì nhìn thấy được: mỗi kết nối là một `Accept` và hai `io.Copy`, đọc hết trong khoảng 250 dòng. Nó cũng không đụng tới iptables của host.

## 8. Giới hạn còn lại

- Service chỉ thấy pod trên cùng node. Muốn đi qua node khác, cần mỗi node một dải IP pod và route giữa chúng.
- Port Service là duy nhất trong cụm; chưa có ClusterIP.
- Chỉ TCP. Không có session affinity, không có health check riêng của proxy ngoài readiness của pod.
- Secret được ghi lúc container khởi động. Đổi Secret thì pod đang chạy không thấy cho tới lần khởi động sau. Kubernetes cập nhật dần file đã mount.
- `/etc/hosts` chỉ có Service cùng namespace (thêm dạng `<tên>.<namespace>`); chưa có DNS.
- Secret không được mã hóa trong loopdb.
