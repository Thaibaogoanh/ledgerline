# loopkube 06: Bảo mật control plane — CA riêng của cụm, TLS 1.3, token theo danh tính, `loopctl`

[Mục lục tài liệu](../README.md) · [loopkube 02 (token, NodeRestriction)](02-node-agent.md) · [loopkube 05](05-services-secrets.md) · [loopdb 15 (TLS cho loopdb)](../loopdb/15-tls.md) · [Kế hoạch giai đoạn 6](../ops/00-plan-loopbox-loopkube.md)

Code:
- CA, chứng chỉ, token, `init`: [pki.go](../../loopkube/internal/pki/pki.go), [cluster.go](../../loopkube/internal/pki/cluster.go);
- client dùng chung cho agent, scheduler, controller manager và `loopctl`: [load.go](../../loopkube/internal/client/load.go) (`client.Load`);
- `loopkube-apiserver init` và `serve --tls-cert/--tls-key`: [main.go](../../loopkube/cmd/loopkube-apiserver/main.go) (`initCluster`, `serverTLS`);
- token và quyền: [auth.go](../../loopkube/internal/apiserver/auth.go) (`Tokens.Identify`, `authorize`);
- `loopctl`: [cmd/loopctl/main.go](../../loopkube/cmd/loopctl/main.go).

Test:
- [pki_test.go](../../loopkube/internal/pki/pki_test.go): chuỗi tin cậy, tên trong chứng chỉ, token, quyền file, không ghi đè;
- [load_test.go](../../loopkube/internal/client/load_test.go): client từ chối cấu hình không an toàn, chỉ tin CA của cụm;
- [tls_test.go](../../loopkube/cmd/loopkube-apiserver/tls_test.go): binary thật, loopdb thật, qua TLS: `401`, `403`, TLS 1.2 bị từ chối;
- [loopctl main_test.go](../../loopkube/cmd/loopctl/main_test.go): apply, get, delete; quyền theo token; lỗi trong manifest;
- `TestControllersOnLoopbox` trong [cluster_test.go](../../loopkube/cmd/loopkube-agent/cluster_test.go): hai agent thật trên loopbox, nói chuyện với API server qua TLS bằng `--ca`.

Tới B5, mọi thành phần đã có token riêng và quyền riêng (B2–B5). Nhưng API server nói HTTP thường, nên chỉ được nghe trên loopback: token đi trên mạng dưới dạng chữ rõ thì ai nghe được gói tin cũng có token. B6 thêm ba thứ:
- **TLS 1.3** với một CA riêng của cụm, do `loopkube-apiserver init` tạo;
- **một cách duy nhất để tạo client** (`client.Load`), dùng chung cho mọi chương trình, không cho phép gửi token qua HTTP ra ngoài máy;
- **`loopctl`**, đọc manifest JSON.

## 1. Dùng thế nào

```bash
# Một lần, trên máy quản trị: CA, chứng chỉ API server, một token cho mỗi danh tính.
loopkube-apiserver init --dir cluster --san 10.0.0.1 --san api.local --node node-1 --node node-2
#   ca.pem             CA của cụm: mọi client tin cái này (0644)
#   ca-key.pem         khóa CA: ai có nó thì làm được chứng chỉ cụm tin (0600; cất đi chỗ khác)
#   apiserver.pem      chứng chỉ API server, cho 10.0.0.1 và api.local (0644)
#   apiserver-key.pem  khóa của nó (0600)
#   tokens             SHA-256 của từng token kèm danh tính, cho --tokens-file (0600)
#   token-admin, token-scheduler, token-controller, token-node-node-1, token-node-node-2  (0600)

# API server: chỉ TLS 1.3.
loopkube-apiserver serve --listen 10.0.0.1:6443 \
    --tls-cert cluster/apiserver.pem --tls-key cluster/apiserver-key.pem --tokens-file cluster/tokens \
    --db 127.0.0.1:5434 --db-ca loopdb-ca.pem --db-user kube --db-password-file /run/secrets/kube-pw

# Mỗi thành phần chỉ nhận ca.pem và token của chính nó.
loopkube-scheduler          --api https://10.0.0.1:6443 --ca ca.pem --token-file token-scheduler
loopkube-controller-manager --api https://10.0.0.1:6443 --ca ca.pem --token-file token-controller
loopkube-agent --node node-1 --api https://10.0.0.1:6443 --ca ca.pem --token-file token-node-node-1 ...

# Người vận hành.
export LOOPKUBE_API=https://10.0.0.1:6443 LOOPKUBE_CA=cluster/ca.pem LOOPKUBE_TOKEN_FILE=cluster/token-admin
loopctl apply -f app.json
loopctl get pods -A
loopctl get secret db-pass -o json            # giá trị bị che: "(19 bytes; --reveal to show)"
loopctl delete -f app.json
```

`init` chỉ in tên file, không bao giờ in token hay khóa (test kiểm: nội dung của mọi file `token-*` và `*-key.pem`, kể cả hash của token, không có trong output).

## 2. CA riêng của cụm

### 2.1 Vì sao không dùng CA công khai

Client nạp đúng một CA: `ca.pem` của cụm. `tls.Config.RootCAs` được đặt, nên Go không dùng kho CA của hệ điều hành. Hệ quả:
- chứng chỉ do một CA công khai cấp (dù hợp lệ cho đúng tên đó) không qua được;
- chứng chỉ của **một cụm loopkube khác** cũng không qua được: mỗi `init` tạo một cặp khóa CA mới.

Test `TestLoadTrustsTheClusterCAOnly` dựng hai cụm, cho client của cụm này gọi server của cụm kia: lỗi `certificate signed by unknown authority`, và server **không nhận được request nào** (đếm bằng một bộ đếm trong handler). Đây là điều quan trọng nhất: token chỉ được gửi sau khi server đã chứng minh nó giữ khóa của một chứng chỉ do CA này cấp cho đúng tên đang gọi.

### 2.2 Một handshake TLS 1.3, và token nằm ở đâu trong đó

```
client                                                   API server
  ClientHello (key_share ECDHE, các bộ mã AEAD)   ─────►
                                                  ◄─────  ServerHello (key_share)
                                                          ── từ đây mọi thứ đã mã hóa ──
                                                  ◄─────  EncryptedExtensions
                                                  ◄─────  Certificate (apiserver.pem)
                                                  ◄─────  CertificateVerify (ký bằng apiserver-key)
                                                  ◄─────  Finished
  kiểm: chuỗi tới ca.pem? tên/IP đang gọi có trong SAN?
        chữ ký CertificateVerify đúng khóa trong chứng chỉ?
  Finished                                        ─────►
  GET /api/v1/... Authorization: Bearer <token>   ─────►   (chỉ tới đây token mới rời máy)
```

- Bên nghe trộm thấy ClientHello và ServerHello, không thấy gì sau đó. TLS 1.3 mã hóa cả chứng chỉ.
- Kẻ đứng giữa có thể gửi một chứng chỉ khác. Nhưng nó không có chữ ký của CA cụm, nên client dừng trước khi gửi request.
- Kẻ đứng giữa có thể chép nguyên chứng chỉ thật. Nhưng nó không có `apiserver-key.pem`, nên không ký được `CertificateVerify`.
- Mỗi kết nối có khóa phiên riêng từ ECDHE. Sau này lộ `apiserver-key.pem` thì cũng không giải mã được phiên đã ghi lại (forward secrecy).

**Vì sao chỉ TLS 1.3** (`MinVersion: tls.VersionTLS13` cả hai phía): bản 1.3 bỏ hẳn những thứ từng gây lỗ hổng ở 1.2:
- trao đổi khóa RSA (không có forward secrecy);
- CBC và các bộ mã không AEAD (padding oracle);
- renegotiation và nén (CRIME).

Mọi client trong cụm là chương trình loopkube viết bằng Go, nên không cần tương thích ngược. Test kết nối bằng `MaxVersion: TLS12` thì handshake thất bại; bằng 1.3 thì thành công.

### 2.3 Chứng chỉ chứa gì

| | CA (`ca.pem`) | API server (`apiserver.pem`) |
|---|---|---|
| khóa | ECDSA P-256 | ECDSA P-256, khóa mới |
| `IsCA` | có, `MaxPathLen 0`: chỉ ký được chứng chỉ lá, không ký được CA trung gian | không |
| `KeyUsage` | `CertSign`, `CRLSign` | `DigitalSignature` |
| `ExtKeyUsage` | — | chỉ `ServerAuth`: không dùng làm chứng chỉ client được |
| tên | — | đúng các `--san`: DNS và IP |
| hạn | 10 năm | 1 năm, không bao giờ quá hạn CA |
| serial | 128 bit ngẫu nhiên | 128 bit ngẫu nhiên |
| `NotBefore` | lùi 5 phút | lùi 5 phút (máy có đồng hồ chậm một chút vẫn chấp nhận) |

Test `TestInitMakesAChainForTheServerOnly` kiểm từng dòng:
- chứng chỉ qua được với `localhost`, `api.local`, `127.0.0.1`;
- không qua với `evil.example`, `10.0.0.1`, hay `api.local.evil.example`;
- không qua khi dùng làm chứng chỉ client;
- không qua với CA của cụm khác, hay với kho CA của hệ thống.

**Vì sao ECDSA P-256 mà không RSA:** khóa 256 bit đủ mạnh tương đương RSA 3072, tạo trong vài mili giây thay vì cả giây, và chữ ký nhỏ hơn nhiều, nên handshake nhẹ hơn. Thư viện chuẩn của Go có cài đặt P-256 chạy hằng thời gian (constant-time).

### 2.4 Ghi khóa ra đĩa

`WriteNew` mở file với `O_CREATE|O_EXCL` và mode `0600` **ngay trong lời gọi `open`**:
- không có lúc nào khóa nằm trong một file người khác đọc được. Cách "ghi xong rồi `chmod`" có một khoảng hở như vậy;
- `O_EXCL` làm `open` thất bại nếu file đã có. `init` không bao giờ ghi đè khóa CA của một cụm đang chạy: ghi đè là mất CA, mọi node phải cấu hình lại;
- `init` cũng từ chối một thư mục đã có file (`TestInitNeverOverwrites` kiểm khóa CA không đổi một byte).

Sau khi ghi là `fsync`: mất điện ngay sau `init` thì không còn một khóa rỗng nằm đó.

Phía đọc thì kiểm như `ssh`: `CheckPrivate` từ chối khóa hay token mà group hoặc người khác đọc được (`mode & 077 != 0`), với thông báo `chmod 600 it`. Cả `serve --tls-key` và mọi `--token-file` đều đi qua kiểm tra này. Trên Windows, bit quyền không có nghĩa nên không kiểm.

## 3. Token

- **32 byte ngẫu nhiên** từ `crypto/rand`, viết dạng hex: 256 bit, không đoán được.
- **Mỗi danh tính một file** (`token-admin`, `token-node-node-1`...). Mỗi thành phần chỉ nhận token của chính nó: lộ token của node-1 thì kẻ tấn công chỉ có quyền của node-1 (loopkube 02, 05).
- **API server chỉ giữ SHA-256 của token.** Ai đọc được `tokens` cũng không có token nào. Test kiểm không token nào nằm trong file đó.

**Vì sao SHA-256 là đủ, không cần bcrypt hay scrypt:** bcrypt chậm cố ý để làm khó việc thử từng mật khẩu, vì mật khẩu người đặt thì ít entropy (vài chục bit). Token ở đây có 256 bit ngẫu nhiên. Thử hết 2^256 khả năng là bất khả thi dù mỗi phép băm nhanh đến đâu. SCRAM của loopdb thì ngược lại: nó giữ mật khẩu do người đặt, nên kéo dài bằng PBKDF2 nhiều vòng.

**Không so sánh token từng byte.** `Identify` băm token rồi tra trong một map theo hash. Kẻ tấn công không dùng thời gian phản hồi để đoán dần từng byte được: thời gian phụ thuộc vào hash, mà hash thì không đoán ngược được.

Token đọc từ file, không bao giờ từ tham số dòng lệnh (`/proc/<pid>/cmdline` ai trên máy cũng đọc được). `loopctl` cũng vậy: `--token-file` hoặc `$LOOPKUBE_TOKEN_FILE`, không có `--token`.

## 4. Phân quyền

Bốn loại danh tính, quyền cố định (B2–B5 đã có; B6 kiểm lại qua TLS):

| | đọc | ghi |
|---|---|---|
| `admin` | mọi thứ | mọi thứ |
| `scheduler` | nodes, pods | `bind` pod; status của pod **chưa** bind (để ghi lý do `Unschedulable`) |
| `controller` | nodes, pods, replicasets, statefulsets, services, endpoints | tạo/xóa pod; status của node, replicaset, statefulset; endpoints trọn vẹn. **Không** secret, **không** bind |
| `node:<tên>` | nodes, pods, services, endpoints; `get` một secret mà pod **trên node này** dùng | Node của chính nó; status của pod bind vào nó |

Gọi không có token, hay token không có trong file → `401` kèm `WWW-Authenticate: Bearer realm="loopkube"`. Có token nhưng không có quyền → `403`, thông báo nói rõ ai không được làm gì (`node:node-1 may not bind pods web`). Riêng `/healthz` không cần token, để kiểm sống.

## 5. Client: một cách tạo, không có đường tắt

Trước B6, mỗi chương trình tự đọc token và gọi `client.New(url, token)`. Bây giờ agent, scheduler, controller manager và `loopctl` cùng gọi `client.Load(api, tokenFile, caFile)`. Hàm này từ chối:

| Cấu hình | Lý do |
|---|---|
| `https://` mà không có `--ca` | không có CA thì phải tin kho CA hệ thống, tức tin cả thế giới |
| `--ca` không chứa chứng chỉ PEM | |
| `http://` tới địa chỉ không phải loopback | token đi dạng chữ rõ trên mạng |
| scheme khác `http`/`https`, URL không có host | |
| token file group/người khác đọc được, hoặc rỗng | |

Mặc định của `--api` đổi thành `https://127.0.0.1:6443`. `http://` chỉ còn dùng được với `127.0.0.0/8`, `::1` hay `localhost`: test chạy API server trong cùng tiến trình, và lưu lượng trên loopback không rời khỏi máy.

Phía server đối xứng: `serve` đòi `--tls-cert` và `--tls-key`. Chạy không TLS phải ghi rõ `--insecure-http`, và chỉ được khi `--listen` là địa chỉ loopback. `--listen 0.0.0.0:6443 --insecure-http` bị từ chối ngay, trước khi đọc mật khẩu DB. Nối HTTP thường vào cổng TLS thì Go trả `400 Client sent an HTTP request to an HTTPS server` và không phục vụ gì.

## 6. `loopctl`

```
loopctl [--api URL] [--ca FILE] [--token-file FILE] COMMAND
  apply  -f FILE|-                                   tạo, hoặc sửa cho khớp manifest
  get    RESOURCE [NAME] [-n NS | -A] [-o json] [--reveal]
  delete RESOURCE NAME [-n NS]  |  delete -f FILE|-
```

- **Manifest** là JSON: một object, nhiều object nối nhau, một mảng, hay `{"items": [...]}`. Một file có thể chứa Secret, Service, ReplicaSet cùng lúc (như `kubectl apply -f` với nhiều document).
- **Trường lạ ở cấp trên cùng là lỗi** (`DisallowUnknownFields`). Gõ nhầm `"metdata"` thì `loopctl` báo `unknown field "metdata"`, thay vì tạo một object không tên rồi để server báo một lỗi khó hiểu.
- **Namespace:** lấy từ `metadata.namespace`, nếu không có thì từ `-n`, nếu không có nữa thì `default`. Manifest ghi `a` mà `-n b` thì báo lỗi, không tự chọn một bên. Loại không có namespace (Node) mà ghi namespace thì báo lỗi.
- **`apply` là "đưa về đúng như manifest":**
  - chưa có thì tạo (`created`);
  - có rồi và spec, nhãn, annotation, data giống hệt thì không làm gì (`unchanged`);
  - khác thì sửa (`configured`). Phần còn lại giữ nguyên như cụm đang có: `status`, `uid`, `ownerReferences`, `resourceVersion` lấy từ bản vừa đọc.
  - Gặp `409` (ai đó sửa chen vào) thì đọc lại và thử lại, tối đa 5 lần. Đây cũng là optimistic concurrency mà controller dùng.
- **Một object lỗi không chặn các object khác.** Exit code thì vẫn là 1, để script biết có gì đó hỏng.
- **Secret không vô tình hiện ra màn hình.**
  - Bảng chỉ có số khóa.
  - `-o json` thay mỗi giá trị bằng `(N bytes; --reveal to show)`.
  - Muốn thấy giá trị thì phải gõ `--reveal`. Kubernetes trả base64, nhìn qua thì tưởng đã che nhưng thật ra ai cũng giải được.
- **Bảng theo loại:**
  - Pod: NODE, PHASE (kèm lý do như `Pending/Unschedulable`), READY, RESTARTS, IP;
  - Node: READY, ADDRESS;
  - ReplicaSet và StatefulSet: `ready/replicas`;
  - Service: `port->targetPort` và selector;
  - Endpoints: các `ip:port`.

## 7. Bằng chứng

| Kế hoạch đòi | Test | Kết quả |
|---|---|---|
| gọi không có token → `401` | `TestServeOverTLS` (binary thật, loopdb thật, TLS) | không token: `401`; token 64 số 0: `401` |
| token của node gọi API của scheduler → `403` | cùng test | `node:node-1` gọi `bind` → `403`. Thêm: `controller` gọi `bind` → `403`; `scheduler` tạo pod → `403`; `scheduler` gọi `bind` thì qua được kiểm quyền (dừng ở `422` vì node chưa tồn tại, không phải `401`/`403`) |

Cũng trong `TestServeOverTLS`: HTTP thường vào cổng TLS thì không được phục vụ; TLS 1.2 thì handshake thất bại; TLS 1.3 với `ca.pem` thì thành công.

Các test khác:
- `TestServeRefusesUnsafeListening`: `serve` từ chối khi:
  - thiếu `--tls-cert` hoặc `--tls-key`;
  - có `--insecure-http` mà `--listen 0.0.0.0` hay `10.0.0.5`;
  - vừa `--insecure-http` vừa có TLS;
  - đảo chứng chỉ với khóa;
  - (Linux) khóa mode 0644.

  `init` từ chối khi không có `--san`, khi thư mục là một cụm đã có, khi `--san` sai.
- `TestLoadRefusesUnsafeSetups` và `TestLoadTrustsTheClusterCAOnly` (mục 2.1, 5). Có thêm trường hợp CA đúng nhưng chứng chỉ cấp cho `localhost` mà gọi `127.0.0.1`: lỗi, không request nào tới server.
- `TestApplyGetDelete`:
  - apply 3 object → 3 `created`; apply lại → 3 `unchanged`; đổi port → đúng 1 `configured`;
  - `get` theo tên ngắn (`svc`, `rs`);
  - secret bị che, `--reveal` thì hiện;
  - `-n` và `-A`;
  - `delete -f`, rồi `get` → `404`.
- `TestRightsAndMistakes`:
  - token node apply → 3 lần `403`, exit 1; scheduler list secrets → `403`;
  - một object hỏng giữa các object tốt;
  - 8 kiểu manifest sai;
  - lệnh lạ; thiếu `--ca`; CA của cụm khác.
- `TestInitTokens`, `TestInitFileModes` (Linux): 5 token khác nhau, mỗi token ánh xạ đúng danh tính; file khóa và token 0600, thư mục 0700.
- `TestControllersOnLoopbox`: e2e của B4, giờ chạy qua TLS. Hai binary `loopkube-agent` thật với `--api https://127.0.0.1:… --ca ca.pem`, scheduler và controller cũng qua `client.Load`. Kết quả không đổi, không sót gì trên host (WSL).

**Mutation testing.** Runner của B1–B5 thêm 33 mutant cho B6:
- pki: CA ký được CA con, chứng chỉ server là CA, dùng được làm chứng chỉ client, sống lâu hơn CA, token 16 byte, `WriteNew` ghi đè, `LoadCA` nhận khóa của CA khác hay nhận chứng chỉ lá, `init` vào thư mục đã có file, file `tokens` chứa token thật, nhận tên node trùng;
- client: `https` không cần `--ca`, tin kho CA hệ thống, bỏ kiểm chứng chỉ (`InsecureSkipVerify`), `http` tới mọi host, mọi IP đều là loopback, không dùng cấu hình TLS;
- `serve`: `--insecure-http` ở mọi địa chỉ, TLS tùy chọn, không bọc listener bằng TLS, nhận TLS 1.2, vừa HTTP vừa TLS;
- token: thiếu token hay token rỗng thì thành admin (mutant cũ của B2 gắn lại vào code mới, thêm một mutant);
- `loopctl`: không che secret, bỏ qua trường lạ, `apply` không bao giờ `unchanged`, `apply` không ghi spec, bỏ qua mâu thuẫn `-n`, không kiểm `apiVersion`, lỗi một phần mà exit 0, cho Node có namespace, `-A` không có cột namespace, so sánh bỏ qua `data`.

Thêm 7 mutant về quyền file chỉ test trên Linux mới bắt được (Windows không có bit quyền). Một runner riêng áp mutant, cross-compile test, chạy trong WSL: `CheckPrivate` không từ chối gì; khóa CA, khóa server, file token, file `tokens` mode 0644; thư mục 0755; `client.Load` bỏ kiểm quyền token. Kết quả **7/7**.

Lần chạy đầu: 31 bị bắt, 2 sống, 1 viết sai (không biên dịch). Hai mutant sống cùng chỉ ra một chỗ test còn thiếu:
- **thay giá trị secret** mà spec và nhãn giữ nguyên: `apply` phải báo `configured`. Thiếu test thì một `loopctl` bỏ qua `data` khi so sánh sẽ âm thầm không bao giờ đổi được mật khẩu;
- **tên node trùng:** `init` vẫn thất bại, nhưng chỉ vì `O_EXCL` gặp file token đã ghi. Test nay đòi đúng thông báo "bad or repeated node name", tức lỗi được bắt từ đầu chứ không nhờ may.

Mutant "token rỗng thành admin" lúc đầu vẫn sống dù test gửi `Authorization: Bearer `. Lý do: máy chủ HTTP của Go cắt khoảng trắng cuối giá trị header, nên `Bearer ` tới nơi là `Bearer` và bị từ chối ở bước trước. Qua HTTP, mutant này tương đương. Nhưng `Identify` là hàm export, nên có thêm test gọi thẳng nó với chuỗi rỗng. Kết quả cuối: **34/34**, cộng **7/7** trên Linux.

## 8. So với Kubernetes

| | loopkube | Kubernetes (kubeadm) |
|---|---|---|
| tạo PKI | `loopkube-apiserver init`: 1 CA, 1 chứng chỉ server, token | `kubeadm init phase certs`: CA cụm, CA etcd, CA front-proxy, khóa ký service account, chứng chỉ cho apiserver, kubelet-client, etcd peer/server... |
| client chứng minh mình là ai | bearer token (256 bit, server giữ hash) | chứng chỉ client X.509 (CN là user, O là group), token của service account (JWT ký bằng khóa cụm), bootstrap token, OIDC |
| TLS hai chiều (mTLS) | không: client xác thực server bằng CA, server xác thực client bằng token | có: kubelet, controller-manager, scheduler dùng chứng chỉ client |
| phân quyền | 4 loại danh tính, luật viết trong code | RBAC (Role/ClusterRole + Binding, cấu hình được) + Node authorizer + admission (NodeRestriction) |
| cấu hình client | `--api`, `--ca`, `--token-file` hoặc biến môi trường | kubeconfig (cluster, user, context) |
| xoay chứng chỉ, token | chưa có: phải `init` lại hoặc sửa file `tokens` rồi khởi động lại | `kubeadm certs renew`, kubelet tự xin chứng chỉ mới (CSR), token service account có hạn |
| phiên bản TLS | chỉ 1.3 | mặc định từ 1.2 trở lên, chỉnh được bằng `--tls-min-version` |

Bearer token thay cho mTLS là lựa chọn có chủ ý. Với token, quyền gắn với **một file** dễ thu hồi: xóa một dòng trong `tokens` rồi khởi động lại. Thu hồi chứng chỉ client thì cần CRL hoặc OCSP, mà chính Kubernetes cũng không hỗ trợ: chứng chỉ client đã cấp thì có hiệu lực tới khi hết hạn. Đổi lại, token là bí mật dùng chung với server. mTLS thì khóa riêng của client không bao giờ rời máy client.

## 9. Giới hạn còn lại

- **Chưa xoay được.** `tokens` chỉ đọc lúc khởi động. Thêm node, hay thu hồi token, phải khởi động lại API server. Chứng chỉ server hết hạn sau 1 năm, và chưa có lệnh cấp lại (ký lại bằng `LoadCA` + `IssueServer` là đủ, nhưng chưa có lệnh).
- **`ca-key.pem` nằm cùng thư mục** với mọi thứ khác sau `init`. Nó nên được chuyển khỏi máy chạy API server: server không cần nó.
- **Không có mTLS** và không có audit log (ai làm gì lúc nào).
- **Quyền viết trong code**, không có RBAC cấu hình được. Không có danh tính "chỉ đọc" cho người vận hành.
- **loopdb dùng CA riêng của nó** (loopdb-tls, loopdb 15). Hai CA không liên quan: lộ một cái không ảnh hưởng cái kia, nhưng cần quản lý hai bộ.
- **Agent không có API nào cho người khác gọi vào** (không có `exec` hay `logs` từ xa như kubelet), nên node không cần chứng chỉ server. Khi có, mỗi node cần chứng chỉ riêng do CA cụm cấp.
