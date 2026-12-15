# loopbox 06: Mạng — rtnetlink tự viết, bridge, veth, publish port

[Mục lục tài liệu](../README.md) · [loopbox 01](01-namespaces-pivot-root.md) · [loopbox 04](04-lifecycle.md) · [loopbox 05](05-images.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code: [netlink.rs](../../loopbox/src/netlink.rs), [ipam.rs](../../loopbox/src/ipam.rs), [network.rs](../../loopbox/src/network.rs), [proxy.rs](../../loopbox/src/proxy.rs), phần `init` trong [container.rs](../../loopbox/src/container.rs); test [network.rs](../../loopbox/tests/network.rs).

Tới bài 05, container có hai lựa chọn mạng:
- `--net none`: namespace riêng, chỉ có `lo`. An toàn nhưng không nói chuyện được với ai;
- `--net host`: dùng chung mạng của host. Nói chuyện được với mọi thứ nhưng chẳng cô lập gì.

loopkube cần thứ ở giữa: mỗi pod một namespace riêng có địa chỉ IP riêng, các pod gọi được nhau, và host gọi được vào pod qua một port. Docker gọi đó là mạng `bridge`. Bài này làm đúng phần đó, không dùng `ip`, không dùng iptables, không dùng thư viện. Mọi thứ đi qua socket netlink, và loopbox tự ghép từng byte của message.

## 1. Dùng thế nào

```bash
sudo loopbox create --name web --rootfs ./www --net bridge --publish 8080:80 -- httpd -f -p 80
sudo loopbox start web
sudo loopbox state web | grep ip        # ip=10.88.0.2
curl http://127.0.0.1:8080/             # qua proxy trên host vào container
sudo loopbox run --rootfs ./www --net bridge -- wget -qO- http://10.88.0.2/   # container gọi container
```

## 2. Hình dạng mạng

```text
 host network namespace                         container (network namespace riêng)
┌──────────────────────────────────────┐       ┌──────────────────────────────┐
│ loopbr0  10.88.0.1/16  (bridge)      │       │ eth0  10.88.0.2/16           │
│   └── lb0a580002 ◀──── veth ─────────┼───────┼──▶ (đầu kia, đổi tên eth0)   │
│   └── lb0a580003 ◀── veth của container khác │ default via 10.88.0.1        │
│ proxy :8080 ──TCP──▶ 10.88.0.2:80     │       │ lo    127.0.0.1              │
└──────────────────────────────────────┘       └──────────────────────────────┘
```

- **Bridge** là một switch ảo trong kernel. Mọi đầu veth phía host cắm vào nó nên các container cùng một mạng L2. Bridge có địa chỉ `10.88.0.1`, vừa là gateway của container, vừa cho host một route tới `10.88.0.0/16`.
- **veth** là một cặp card mạng ảo nối nhau như một sợi cáp: gói vào đầu này thì ra đầu kia. Một đầu ở lại host, đầu kia được chuyển vào namespace của container.
- **Tên đầu veth phía host suy ra từ IP**: `lb` + địa chỉ dạng hex (`10.88.0.2` → `lb0a580002`). Tên vì thế luôn duy nhất, vừa giới hạn 15 ký tự của kernel, và nhìn lease là biết veth nào của nó.

## 3. rtnetlink viết tay

`ip link add`, `ip addr add`, `ip route add` đều chỉ là gửi message qua socket `AF_NETLINK`/`NETLINK_ROUTE`. Một message:

```text
nlmsghdr   (16 byte)  len, type (RTM_NEWLINK...), flags, seq, pid
ifinfomsg  (16 byte)  family, type, index, flags, change   ← hoặc ifaddrmsg (8), rtmsg (12)
rtattr...             len u16, type u16, giá trị, đệm tới bội số 4
```

Tạo cặp veth là ví dụ khó nhất, vì thông tin của đầu kia lồng ba lớp:

```text
RTM_NEWLINK + ifinfomsg
  IFLA_IFNAME "lb0a580002"
  IFLA_LINKINFO (nested)
    IFLA_INFO_KIND "veth"
    IFLA_INFO_DATA (nested)
      VETH_INFO_PEER (nested)
        ifinfomsg của đầu kia      ← một struct thô nằm giữa danh sách attribute
        IFLA_IFNAME "lp0a580002"
```

Mỗi request đặt cờ `NLM_F_ACK`. Kernel trả một message `NLMSG_ERROR` có trường error: 0 là thành công, `-errno` là lỗi (ví dụ `-17` EEXIST). Unit test kiểm bố cục byte của message (độ dài, đệm, độ dài của attribute lồng nhau) và cách phân biệt ACK với lỗi. Phần còn lại chỉ kiểm được bằng kernel thật, qua test tích hợp.

## 4. Đưa veth vào container mà không cần bắt tay

Thứ tự tự nhiên là: init tạo network namespace → host chuyển veth vào namespace đó → init cấu hình bên trong. Làm vậy thì host và init phải chờ nhau qua một pipe nữa.

loopbox dùng một tính chất của socket: **socket thuộc về namespace nơi nó được tạo, mãi mãi**, kể cả khi tiến trình giữ nó đã sang namespace khác. Vì vậy init tự làm hết:

1. Còn ở namespace của host: mở socket netlink `host`, tra index của đầu veth `lp…`.
2. `unshare(CLONE_NEWNET)`: init giờ ở namespace mới, trống trơn.
3. Mở `/proc/self/ns/net` (namespace mới), rồi qua socket **cũ** gửi `RTM_SETLINK` với `IFLA_NET_NS_FD`: veth rời namespace của host và sang namespace mới.
4. Mở socket mới (thuộc namespace mới): đổi tên thành `eth0`, gán địa chỉ, bật `eth0` và `lo`, thêm route mặc định qua `10.88.0.1`.

Tất cả diễn ra khi init còn đủ capability, trước khi hạ quyền và trước seccomp.

Tại sao dùng `IFLA_NET_NS_FD` mà không dùng `IFLA_NET_NS_PID`? Kernel đọc pid đó trong **pid namespace của bên gửi**. Bên gửi là init, mà trong namespace của nó init là PID 1, không phải pid mà host nhìn thấy. Một file descriptor thì không có sự mơ hồ đó.

## 5. Cấp phát IP: lease và khóa

Lease nằm ở `/run/loopbox/net/<inode của network namespace>/leases`, mỗi dòng một `địa chỉ tên`, ghi bằng file tạm rồi `rename`, có `flock` bao quanh. Mỗi network namespace có một bộ lease riêng, đúng như mỗi namespace có bridge riêng. Nhờ vậy test chạy trong namespace riêng không bao giờ tranh địa chỉ với nhau.

Ghi lease và tạo veth diễn ra **dưới cùng một khóa**. Hệ quả là một bất biến: ra khỏi khóa, mọi lease đều có veth của nó. Vì vậy "lease còn mà veth mất" chắc chắn nghĩa là container đã chết. Khi namespace của container chết, kernel tự hủy cả hai đầu veth. Lần cấp phát sau thu hồi những lease như vậy.

Đây là lời giải cho trường hợp xấu nhất của bài 04: monitor bị `kill -9` nên không kịp trả lease. Container chết theo (parent-death signal), kernel xóa veth, và địa chỉ được cấp lại cho container kế tiếp. Test `a_lease_left_by_a_killed_monitor_is_reclaimed` làm đúng kịch bản đó và kiểm container sau nhận lại **đúng địa chỉ cũ**.

## 6. Publish port: proxy TCP một tiến trình

`--publish 8080:80` mở port 8080 trên host và chuyển mỗi kết nối tới `10.88.0.x:80`. Proxy là một tiến trình riêng với một vòng `poll(2)` duy nhất, không thread, phục vụ mọi port của một container. Mỗi chiều kết nối có bộ đệm 64 KiB; đệm đầy thì ngừng đọc chiều đó (backpressure).

Ba chi tiết dễ sai:

- **Half-close.** Bên gửi xong thì `shutdown(SHUT_WR)`, nhưng vẫn chờ trả lời. Proxy phải chuyển EOF sang phía bên kia **sau khi** đã ghi hết dữ liệu còn đệm, chứ không đóng cả kết nối. Unit test gửi 300.000 byte, half-close, rồi chờ nhận lại đúng 300.000 byte đã đảo ngược.
- **Bind port trước khi tạo gì khác.** Port đã có người dùng thì container bị từ chối ngay, chưa có lease hay veth nào phải dọn. Test kiểm danh sách lease và danh sách link không đổi sau lần từ chối.
- **Proxy không được giữ pipe của người khác.** Proxy được fork từ monitor nên thừa hưởng mọi descriptor. Nếu nó giữ pipe lỗi, `create` (đang chờ EOF trên pipe đó) sẽ treo mãi; nếu giữ pipe log, bộ bơm log không bao giờ kết thúc. Proxy vì thế trỏ stdio vào `/dev/null` và đóng mọi descriptor trừ socket đang lắng nghe. Ở đây dùng `close(2)` trực tiếp chứ không dùng `OwnedFd`: từ Rust 1.82, đóng lại một descriptor đã đóng qua `OwnedFd` sẽ làm bản debug abort.

Docker cũng có `docker-proxy` cho đúng việc này, nhưng chủ yếu dựa vào luật iptables DNAT; proxy chỉ dùng cho kết nối từ chính host. loopbox chưa có iptables (xem giới hạn).

## 7. Test không đụng tới mạng của máy

Tạo bridge và veth trên host thật sẽ thay đổi mạng của máy chạy test. Trong WSL, mọi distro còn chung một VM và một network namespace. Vì vậy **mỗi test tạo một network namespace riêng**: một tiến trình `unshare --net sleep 1000` giữ namespace, còn mọi lệnh loopbox chạy qua `nsenter --net=/proc/<pid>/ns/net`. Bridge, veth, lease và port publish đều nằm trong đó. Test xong thì giết tiến trình giữ, và kernel xóa sạch cả namespace. Bước cuối của CI kiểm thêm rằng namespace của host không có `loopbr0` hay veth nào, và `/run/loopbox/net/` trống.

## 8. Bằng chứng

**4 test tích hợp** chạy bằng root, cộng **9 unit test mới** (bố cục message netlink, ACK/lỗi, tên interface, cấp phát/thu hồi/đầy subnet, định dạng lease, proxy half-close, parse `--publish`). Toàn bộ loopbox giờ có **92 test**.

| Test | Chứng minh |
|---|---|
| `containers_on_the_bridge_reach_each_other` | Container B tải trang từ `httpd` trong container A qua IP của A. Bên trong có `eth0` với địa chỉ `10.88.x`, `lo`, và `default via 10.88.0.1 dev eth0` |
| `a_published_port_reaches_the_container_from_the_host` | `wget http://127.0.0.1:18080/` từ phía host tới được container. Container thứ hai xin cùng port bị từ chối mà lease và link không đổi. `kill KILL` xong: lease trống, chỉ còn `lo` và `loopbr0`, port không còn trả lời |
| `a_thousand_containers_leak_no_veth_and_no_address` | 1000 container `--net bridge` chạy liên tiếp (151 giây trong WSL, khoảng 150 ms mỗi container, gồm cả tạo veth, cấp lease, dựng namespace và dọn). Sau đó chỉ còn `lo` và `loopbr0`, file lease trống. Biến `LOOPBOX_NET_ROUNDS` cho phép chạy ít vòng hơn; mutation testing dùng 100 |
| `a_lease_left_by_a_killed_monitor_is_reclaimed` | Mục 5 |

**Mutation testing:** 12 mutant mới, mỗi cái build sạch. **11/12 bị bắt**. Ví dụ: không chuyển veth vào container, để `eth0` tắt, bỏ route mặc định, không cắm đầu host vào bridge, bridge không có địa chỉ, không trả lease, không thu hồi lease chết, không dừng proxy, không chuyển EOF, bỏ qua lỗi netlink, cho `--publish` mà không có bridge.

Mutant sống sót là **bỏ `keep_only`**, tức là để proxy giữ mọi descriptor thừa hưởng. Tôi xét từng descriptor và kết luận đây là mutant tương đương với thứ tự gọi hiện tại:
- proxy được fork **trước** khi pipe log tồn tại, nên không giữ nó;
- `create` chờ byte READY chứ không chờ EOF trên pipe lỗi. Khi setup thất bại thì nó có chờ EOF, nhưng monitor giết proxy ngay khi container dừng, nên chỉ chậm đi chút ít chứ không treo;
- monitor chết thì proxy chết theo (parent-death signal), nên `monitor.lock` vẫn được nhả.

`keep_only` vẫn được giữ như một lớp phòng thủ: nếu sau này ai đó fork proxy sau khi đã tạo pipe log, thiếu nó thì bộ bơm log sẽ treo. Ghi lại để không ai tưởng là đã có test cho nó.

## 9. So với Docker và CNI

| | loopbox A5 | Docker `bridge` | Kubernetes + CNI `bridge` |
|---|---|---|---|
| Cấu hình link | rtnetlink tự viết | netlink qua thư viện Go `vishvananda/netlink` | Plugin CNI (cùng thư viện) |
| IPAM | File lease có khóa, theo từng netns | Trong bộ nhớ của `dockerd`, lưu vào DB | Plugin `host-local`: mỗi IP một file có khóa |
| Ai đưa veth vào netns | Init tự kéo qua socket cũ | `dockerd` chuyển vào netns đã tạo sẵn | Runtime tạo netns trước, plugin chuyển vào |
| Publish port | Proxy userspace một tiến trình | iptables DNAT + `docker-proxy` | `hostPort` qua plugin `portmap` (iptables) |
| Ra Internet | Không | iptables MASQUERADE | iptables MASQUERADE |

## 10. Giới hạn

1. **Không ra được Internet.** Cần NAT (iptables/nftables MASQUERADE) và bật `ip_forward` trên host, tức là sửa cấu hình mạng của máy. Ledgerline chỉ cần các thành phần gọi nhau và host gọi vào, nên để sau.
2. **Chỉ TCP được publish**, và chỉ cho kết nối tới host. Không có UDP.
3. **Proxy kết nối tới container theo kiểu chặn** (tối đa 2 giây), nên trong lúc đó các kết nối khác của cùng container phải chờ. Container cùng bridge trả lời hoặc từ chối gần như tức thì nên chuyện này hiếm khi xảy ra.
4. **Chưa có IPv6**, chưa có DNS giữa các container (gọi nhau bằng IP lấy từ `loopbox state`). loopkube ở mốc B sẽ cần tên dịch vụ.
5. **Nếu supervisor bị `kill -9` đúng lúc giữa tạo veth và lúc init kéo veth vào**, đầu veth sẽ nằm lại ở namespace của host, và lease của nó không được thu hồi vì veth vẫn còn. Cửa sổ này rất hẹp và chưa có test cho nó.
