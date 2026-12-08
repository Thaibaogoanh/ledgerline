# Tài liệu toàn bộ hệ thống Stock Exchange Java

> Tài liệu này mô tả đúng trạng thái code hiện tại của repository, luồng xử lý của
> từng API, vai trò của từng framework, dữ liệu, message, testing, vận hành và phần
> còn thiếu để tiến tới production.

## 1. Mục tiêu hệ thống

Hệ thống mô phỏng một sàn giao dịch cổ phiếu có các khả năng chính:

- Nhận lệnh giới hạn mua hoặc bán (`limit order`).
- Hủy lệnh đang nằm trong sổ lệnh.
- Ghép lệnh theo nguyên tắc ưu tiên giá rồi ưu tiên thời gian.
- Hỗ trợ khớp một phần và khớp toàn bộ.
- Trả execution/fill cho bên mua và bên bán.
- Cung cấp snapshot L2 của order book.
- Phát snapshot order book theo WebSocket.
- Có adapter REST, binary TCP/SBE và FIX.
- Có wallet, ledger, risk limit, transactional outbox và reporting database.
- Phát kết quả giao dịch qua Kafka.
- Tổng hợp execution thành nến OHLCV một phút bằng Kafka Streams.
- Có nền tảng Aeron/SBE cho giao tiếp low-latency.
- Có benchmark, property test, replay test, mutation test và chaos tooling.

Hệ thống cố ý chia thành hai vùng:

1. **Trading hot path**: phải nhanh, deterministic, ít allocation, không gọi
   database hoặc Kafka trong matching loop.
2. **Business và reporting path**: cần transaction, persistence, audit,
   reconciliation và khả năng mở rộng nghiệp vụ.

## 2. Trạng thái triển khai hiện tại

### 2.1 Đã chạy được

- Quarkus REST API đặt lệnh, hủy lệnh, đọc lệnh, execution và order book.
- Vert.x WebSocket phát order book.
- Matching engine Java thuần chạy qua một thread Disruptor.
- Price-time priority, partial fill, cancel và deterministic replay.
- Binary TCP decoder dùng wire format SBE cố định.
- QuickFIX/J application adapter chuyển FIX sang domain command.
- Spring back office quản lý wallet, ledger, risk và transactional outbox.
- Kafka bridge bất đồng bộ từ gateway.
- Kafka Streams tạo nến một phút.
- Flyway schema cho PostgreSQL.
- Prometheus/Grafana configuration.
- JUnit, AssertJ, jqwik, ArchUnit/Spring Modulith, Kafka Topology test,
  Quarkus integration test, JMH và jcstress profile.

### 2.2 Chưa được nối hoàn chỉnh

- REST đặt lệnh **chưa gọi RiskService và WalletService trước matching**.
- Gateway hiện inject `DisruptorTradingService` local; chưa thay bằng Aeron client
  chạy sang process matching engine riêng.
- Aeron Archive và Aeron Cluster ba node chưa có runtime launcher hoàn chỉnh.
- QuickFIX/J mới có `Application` adapter; chưa có acceptor/session configuration
  để mở FIX server thực tế.
- Redis đã có trong Compose nhưng chưa được dùng bởi code.
- WebSocket đang phát trực tiếp từ gateway, chưa đọc market-data projection từ Redis.
- Kafka bridge mặc định tắt.
- API key chỉ là cơ chế demo; chưa có OAuth2/JWT/KYC/role authorization.
- Chưa có settlement hoàn chỉnh sau execution.

Vì vậy, phiên bản hiện tại là **correctness-first MVP cộng với nền móng low-latency**,
chưa phải một sàn giao dịch production.

## 3. Kiến trúc tổng thể

```mermaid
flowchart LR
    Client[Retail client] -->|REST JSON| Gateway
    WSClient[Market data client] -->|WebSocket| Gateway
    BinaryClient[Binary client] -->|Length-prefixed SBE TCP| Gateway
    FixClient[Institutional client] -->|FIX| FixAdapter

    subgraph Edge["gateway-quarkus"]
        Gateway[Quarkus REST + Vert.x]
        Auth[API key filter]
        RateLimit[Per-account rate limiter]
        QueryStore[In-memory query store]
        WSHub[WebSocket market-data hub]
        KafkaBridge[Bounded async Kafka bridge]
        FixAdapter[QuickFIX/J adapter]
    end

    Gateway --> Auth
    Auth --> RateLimit
    RateLimit --> TradingPort
    FixAdapter --> TradingPort

    subgraph Core["matching-engine"]
        TradingPort[TradingPort]
        Disruptor[LMAX Disruptor]
        Engine[Deterministic matching engine]
        Books[In-memory order books]
    end

    TradingPort --> Disruptor
    Disruptor --> Engine
    Engine --> Books

    Engine --> QueryStore
    Engine --> WSHub
    Engine --> KafkaBridge

    KafkaBridge -->|trading-order-results| Kafka[(Redpanda/Kafka)]
    KafkaBridge -->|trading-executions| Kafka

    Kafka --> Reporting[Spring reporting consumer]
    Kafka --> Streams[Kafka Streams OHLCV]
    Streams -->|market-data-candles-1m| Kafka

    subgraph BackOffice["backoffice-spring"]
        Wallet[Wallet service]
        Risk[Risk service]
        Outbox[Transactional outbox]
        Reporting
    end

    Wallet --> Postgres[(PostgreSQL)]
    Risk --> Postgres
    Outbox --> Postgres
    Reporting --> Postgres
    Outbox -->|backoffice-events| Kafka
```

## 4. Vì sao dùng nhiều framework

### 4.1 Quarkus

Quarkus phụ trách edge layer:

- REST API.
- Validation.
- Dependency injection.
- Health và Prometheus metrics.
- Khởi động Vert.x WebSocket/TCP server.
- Chứa adapter QuickFIX/J.

Quarkus không chứa thuật toán matching.

### 4.2 Vert.x

Vert.x phụ trách I/O event-driven:

- WebSocket server trên cổng `8090`.
- Binary TCP server trên cổng `8091`.
- Quản lý connection và frame parsing.

Vert.x Event Bus không được dùng để giao tiếp giữa các service.

### 4.3 Plain Java

Matching engine dùng Java thuần vì cần:

- Deterministic.
- Single writer.
- Không phụ thuộc framework lifecycle.
- Dễ benchmark độc lập.
- Dễ replay cùng command log.

### 4.4 LMAX Disruptor

Disruptor chuyển các request đồng thời từ gateway thành một chuỗi xử lý tuần tự:

```text
N gateway threads
       |
       v
Disruptor ring buffer
       |
       v
1 RequestHandler thread
       |
       v
Matching engine
```

Ring buffer có kích thước `65,536`.

`BlockingWaitStrategy` đang được dùng để MVP dễ chạy và không đốt CPU. Khi benchmark
trên dedicated Linux host có thể so sánh với busy-spin strategy.

### 4.5 Aeron, Agrona và SBE

- SBE định nghĩa binary wire format cố định.
- Agrona cung cấp `DirectBuffer`, `UnsafeBuffer`, idle strategy và agent model.
- Aeron cung cấp publication/subscription low-latency và backpressure.

Module Aeron hiện là transport foundation, chưa thay thế local Disruptor trong gateway.

### 4.6 Spring Boot và Spring Modulith

Spring phụ trách:

- PostgreSQL transaction.
- Wallet và ledger.
- Risk counters.
- Flyway migration.
- Transactional outbox.
- Kafka producer/consumer.
- Reporting read model.
- Actuator và Prometheus.

Spring Modulith kiểm tra boundary giữa `wallet`, `risk`, `outbox` và `reporting`.

### 4.7 Kafka/Redpanda

Kafka không nằm trong hot path. Nó dùng cho:

- Reporting.
- Market-data projection.
- Candlestick aggregation.
- Back-office integration events.

Redpanda được dùng trong môi trường local vì tương thích Kafka protocol và dễ chạy
bằng Docker.

## 5. Cấu trúc module

| Module | Vai trò |
|---|---|
| `contracts` | Domain command, result, execution, enum và SBE schema |
| `matching-engine` | Order book, matching, Disruptor adapter, replay, benchmark |
| `aeron-transport` | SBE codec, Aeron publisher, Aeron subscription agent |
| `gateway-quarkus` | REST, WebSocket, binary TCP, FIX, auth, rate limit, Kafka bridge |
| `backoffice-spring` | Wallet, ledger, risk, outbox, reporting read model |
| `market-data-processor` | Kafka Streams tạo nến OHLCV một phút |
| `gateway-benchmark-lab` | So sánh Quarkus REST, raw Vert.x và Spring WebFlux |

## 6. Domain contract

### 6.1 NewOrderCommand

```java
NewOrderCommand(
    commandId,
    clientOrderId,
    accountId,
    symbol,
    side,
    price,
    quantity,
    receivedAtNanos
)
```

Ý nghĩa:

| Trường | Mô tả |
|---|---|
| `commandId` | ID command do adapter/gateway sinh |
| `clientOrderId` | ID do client cung cấp để chống gửi trùng |
| `accountId` | Tài khoản đặt lệnh |
| `symbol` | Mã cổ phiếu, tối đa 12 ký tự |
| `side` | `BUY` hoặc `SELL` |
| `price` | Giá dạng số nguyên |
| `quantity` | Khối lượng dạng số nguyên |
| `receivedAtNanos` | Thời điểm nhận tại adapter, dùng cho đo latency |

### 6.2 CancelOrderCommand

```java
CancelOrderCommand(
    commandId,
    clientOrderId,
    accountId,
    symbol,
    receivedAtNanos
)
```

Lệnh hủy tìm order theo:

```text
symbol + accountId + clientOrderId
```

### 6.3 OrderResult

```java
OrderResult(
    sequence,
    orderId,
    clientOrderId,
    accountId,
    symbol,
    side,
    price,
    status,
    rejectReason,
    originalQuantity,
    filledQuantity,
    remainingQuantity,
    executions
)
```

`accepted()` trả về `true` khi `rejectReason == NONE`.

### 6.4 Execution

Mỗi lần ghép một cặp order tạo một execution:

```java
Execution(
    executionId,
    sequence,
    buyOrderId,
    sellOrderId,
    buyAccountId,
    sellAccountId,
    symbol,
    price,
    quantity
)
```

### 6.5 Order status

| Status | Ý nghĩa |
|---|---|
| `ACCEPTED` | Lệnh hợp lệ và đang nằm trong book, chưa khớp |
| `PARTIALLY_FILLED` | Đã khớp một phần, phần còn lại nằm trong book |
| `FILLED` | Đã khớp hết |
| `CANCELED` | Đã hủy phần còn lại |
| `REJECTED` | Không được nhận |

### 6.6 Reject reason

Các lý do đã định nghĩa:

- `DUPLICATE_CLIENT_ORDER_ID`
- `INVALID_SYMBOL`
- `INVALID_PRICE`
- `INVALID_QUANTITY`
- `UNKNOWN_ORDER`
- `ORDER_ALREADY_TERMINAL`
- `RISK_LIMIT_EXCEEDED`
- `INSUFFICIENT_FUNDS`
- `OUT_OF_SEQUENCE`
- `INTERNAL_ERROR`

Hiện matching engine trực tiếp sinh bốn lý do đầu liên quan validation/lookup:
duplicate, invalid symbol, invalid price, invalid quantity và unknown order.
Các reason về risk/funds/out-of-sequence đã được dành sẵn cho phase tiếp theo.

## 7. Quy ước tiền, giá và quantity

Không dùng `double` trong domain/matching state.

Ví dụ quy ước scale giá là bốn chữ số:

```text
100.2500 USD -> price = 1,002,500
```

FIX adapter đang dùng `PRICE_SCALE = 4`.

Quantity cũng là `long`, không dùng floating point. Product metadata trong phase sau
phải quy định:

- Tick size.
- Lot size.
- Currency.
- Price scale.

## 8. Matching engine

### 8.1 Single-writer

`DeterministicMatchingEngine` cố ý không thread-safe. Tất cả mutation phải đi qua
một thread duy nhất.

Điều này giúp:

- Không cần lock trong order book.
- Không có race condition khi cập nhật state.
- Cùng input order luôn tạo cùng output execution.
- Replay dễ kiểm chứng.

### 8.2 Sequence

Engine có:

- `nextSequence`
- `nextOrderId`
- `nextExecutionId`

Khi nhận một command:

1. Command lấy một sequence.
2. Mỗi execution tạo ra lấy thêm một sequence.
3. `lastSequence()` trả `nextSequence - 1`.

Ví dụ:

```text
sequence 1: SELL order accepted
sequence 2: BUY order received
sequence 3: execution giữa BUY và SELL
```

`OrderResult.sequence` là sequence của command. Mỗi `Execution` có sequence riêng.

### 8.3 Validation

New order bị reject khi:

- Symbol rỗng.
- Symbol dài hơn 12 ký tự.
- Price nhỏ hơn hoặc bằng 0.
- Quantity nhỏ hơn hoặc bằng 0.
- `(accountId, clientOrderId)` đã từng được dùng.

Client order ID không được tái sử dụng kể cả order cũ đã fill hoặc cancel.

### 8.4 Cấu trúc order book

Mỗi symbol có một `SymbolOrderBook`:

```text
SymbolOrderBook
├── bids: TreeMap giảm dần theo giá
├── asks: TreeMap tăng dần theo giá
└── activeOrders: HashMap<accountId + clientOrderId, EngineOrder>
```

Bid tốt nhất:

```text
bids.firstEntry()
```

Ask tốt nhất:

```text
asks.firstEntry()
```

Mỗi mức giá là `PriceLevel`:

```text
PriceLevel
├── price
├── totalQuantity
├── orderCount
├── head
└── tail
```

Các order trong cùng price level là intrusive doubly-linked list:

```text
head <-> order 1 <-> order 2 <-> order 3 <-> tail
```

Nhờ vậy:

- Thêm order vào cuối queue: O(1).
- Lấy order đầu queue để match: O(1).
- Tìm order cần cancel: O(1) trung bình nhờ HashMap.
- Xóa order khỏi linked list: O(1).
- Tìm best bid/ask: O(log P) khi TreeMap thay đổi, O(1) để lấy first entry,
  với `P` là số mức giá.

### 8.5 Điều kiện crossing

Buy order có thể match khi:

```text
buy.limitPrice >= bestAsk
```

Sell order có thể match khi:

```text
sell.limitPrice <= bestBid
```

### 8.6 Giá execution

Execution dùng giá của **resting order**, không dùng giá của incoming order.

Ví dụ:

```text
Book đang có SELL 4 cổ phiếu giá 100.00
Incoming BUY 10 cổ phiếu giới hạn 101.00
```

Kết quả:

- Khớp 4 tại giá 100.00.
- BUY còn 6.
- BUY chuyển thành `PARTIALLY_FILLED`.
- Phần còn 6 nằm ở bid 101.00.

### 8.7 Price-time priority

Engine:

1. Chọn giá tốt nhất.
2. Trong cùng giá, lấy order tại `head`.
3. Order đến trước được match trước.

Đây là FIFO trong từng price level.

### 8.8 Partial fill

Quantity khớp:

```text
matched = min(incoming.remaining, resting.remaining)
```

Sau khi trừ:

- Resting remaining bằng 0: xóa khỏi book, status `FILLED`.
- Resting còn quantity: status `PARTIALLY_FILLED`.
- Incoming bằng 0: status `FILLED`.
- Incoming còn quantity:
  - Chưa khớp gì: `ACCEPTED`.
  - Đã khớp một phần: `PARTIALLY_FILLED`.
  - Sau đó thêm vào book cùng side.

### 8.9 Cancel

Luồng cancel:

1. Lấy order book theo symbol.
2. Tìm order bằng `(accountId, clientOrderId)`.
3. Không tìm thấy: `REJECTED/UNKNOWN_ORDER`.
4. Tìm thấy: xóa khỏi linked list và active order map.
5. Chuyển status sang `CANCELED`.

Chỉ phần quantity chưa khớp mới bị hủy.

## 9. DisruptorTradingService

Gateway không gọi engine mutation trực tiếp từ nhiều thread.

Luồng:

```mermaid
sequenceDiagram
    participant API as REST/FIX/TCP thread
    participant Ring as Disruptor ring buffer
    participant Handler as Single RequestHandler
    participant Engine as Matching engine

    API->>Ring: Publish EngineRequest
    Ring->>Handler: Consume theo sequence
    Handler->>Engine: submit/cancel/snapshot
    Engine-->>Handler: OrderResult/Snapshot
    Handler-->>API: Complete CompletableFuture
```

Mỗi request chờ tối đa hai giây. Timeout hoặc exception được bọc thành
`TradingServiceException`.

`CompletableFuture` tạo allocation tại edge. Matching algorithm vẫn single-writer,
nhưng chưa hoàn toàn allocation-free.

## 10. REST API của gateway

Base URL local:

```text
http://localhost:8080/api/v1
```

Content type:

```text
application/json
```

### 10.1 Authentication

Mặc định local:

```properties
gateway.auth.enabled=false
```

Profile production:

```properties
%prod.gateway.auth.enabled=true
```

Khi bật, request phải có:

```http
X-API-Key: change-me
```

So sánh API key dùng `MessageDigest.isEqual` để giảm timing side-channel.

Các endpoint `/q/*` không bị filter API key.

### 10.2 Rate limit

Mặc định:

```text
1,000 order/cancel request mỗi account mỗi giây trên mỗi gateway instance
```

Implementation là in-memory fixed-second window.

Khi vượt giới hạn:

```http
HTTP 429
```

```json
{
  "error": "rate_limit_exceeded"
}
```

Giới hạn hiện không distributed. Nếu chạy nhiều gateway replica, mỗi replica có
counter riêng. Redis có thể được dùng để giải quyết trong phase sau.

## 11. API đặt lệnh

### 11.1 Request

```http
POST /api/v1/orders
Content-Type: application/json
```

```json
{
  "clientOrderId": "buy-1001",
  "accountId": 101,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 1000000,
  "quantity": 10
}
```

Validation tại gateway:

- `clientOrderId`: không rỗng, tối đa 32 ký tự.
- `accountId`: số dương.
- `symbol`: không rỗng, tối đa 12 ký tự.
- `side`: bắt buộc.
- `price`: số dương.
- `quantity`: số dương.
- JSON có field lạ bị reject vì `fail-on-unknown-properties=true`.

### 11.2 Luồng logic hiện tại

```mermaid
sequenceDiagram
    participant C as Client
    participant A as ApiKeyFilter
    participant R as RateLimiter
    participant API as OrderResource
    participant D as Disruptor
    participant E as MatchingEngine
    participant Q as QueryStore
    participant W as WebSocketHub
    participant K as AsyncKafkaBridge

    C->>A: POST /orders
    A->>R: Request hợp lệ
    R->>API: Cho phép account
    API->>API: Sinh commandId
    API->>D: NewOrderCommand
    D->>E: Xử lý trên single writer
    E->>E: Validate + match + update book
    E-->>D: OrderResult
    D-->>API: Complete future
    API->>Q: Lưu result/executions trong RAM
    API->>K: Enqueue result nếu Kafka bật
    API->>E: Lấy snapshot depth 10
    E-->>API: OrderBookSnapshot
    API->>W: Broadcast snapshot
    API-->>C: HTTP 202 hoặc 422
```

### 11.3 Response accepted

```http
HTTP 202 Accepted
```

Ví dụ order chưa khớp:

```json
{
  "sequence": 1,
  "orderId": 1,
  "clientOrderId": "buy-1001",
  "accountId": 101,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 1000000,
  "status": "ACCEPTED",
  "rejectReason": "NONE",
  "originalQuantity": 10,
  "filledQuantity": 0,
  "remainingQuantity": 10,
  "executions": []
}
```

Ví dụ khớp một phần:

```json
{
  "sequence": 5,
  "orderId": 3,
  "clientOrderId": "buy-1002",
  "accountId": 101,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 1010000,
  "status": "PARTIALLY_FILLED",
  "rejectReason": "NONE",
  "originalQuantity": 10,
  "filledQuantity": 4,
  "remainingQuantity": 6,
  "executions": [
    {
      "executionId": 1,
      "sequence": 6,
      "buyOrderId": 3,
      "sellOrderId": 2,
      "buyAccountId": 101,
      "sellAccountId": 202,
      "symbol": "AAPL",
      "price": 1000000,
      "quantity": 4
    }
  ]
}
```

### 11.4 Response rejected

Engine reject trả:

```http
HTTP 422 Unprocessable Entity
```

Ví dụ duplicate:

```json
{
  "sequence": 7,
  "orderId": 0,
  "clientOrderId": "buy-1001",
  "accountId": 101,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 1000000,
  "status": "REJECTED",
  "rejectReason": "DUPLICATE_CLIENT_ORDER_ID",
  "originalQuantity": 10,
  "filledQuantity": 0,
  "remainingQuantity": 10,
  "executions": []
}
```

Bean validation thất bại trả HTTP 400.

## 12. API hủy lệnh

### 12.1 Request

```http
POST /api/v1/orders/{clientOrderId}/cancel
Content-Type: application/json
```

```json
{
  "accountId": 101,
  "symbol": "AAPL"
}
```

### 12.2 Luồng logic

1. API key filter.
2. Rate limit theo account.
3. Gateway sinh `commandId`.
4. Tạo `CancelOrderCommand`.
5. Disruptor chuyển command đến single writer.
6. Engine tìm symbol book.
7. Engine tìm active order bằng account + client order ID.
8. Nếu có, xóa order khỏi price level và active map.
9. Lưu kết quả vào query store.
10. Phát Kafka nếu bật.
11. Broadcast snapshot WebSocket.

### 12.3 Thành công

```http
HTTP 202 Accepted
```

```json
{
  "sequence": 8,
  "orderId": 1,
  "clientOrderId": "buy-1001",
  "accountId": 101,
  "symbol": "AAPL",
  "side": "BUY",
  "price": 1000000,
  "status": "CANCELED",
  "rejectReason": "NONE",
  "originalQuantity": 10,
  "filledQuantity": 4,
  "remainingQuantity": 6,
  "executions": []
}
```

### 12.4 Không tìm thấy

```http
HTTP 404 Not Found
```

Result có:

```json
{
  "status": "REJECTED",
  "rejectReason": "UNKNOWN_ORDER"
}
```

## 13. API đọc order

```http
GET /api/v1/orders/{clientOrderId}
```

Gateway đọc `OrderQueryStore` trong RAM.

Thành công:

```http
HTTP 200
```

Không có key:

```http
HTTP 404
```

Đây không phải query từ PostgreSQL.

## 14. API đọc executions

```http
GET /api/v1/executions
```

Trả toàn bộ execution đang giữ trong `CopyOnWriteArrayList` của gateway:

```json
[
  {
    "executionId": 1,
    "sequence": 3,
    "buyOrderId": 2,
    "sellOrderId": 1,
    "buyAccountId": 101,
    "sellAccountId": 202,
    "symbol": "AAPL",
    "price": 1000000,
    "quantity": 4
  }
]
```

Endpoint hiện:

- Không pagination.
- Không filter.
- Không persistent.
- Mất dữ liệu khi gateway restart.

## 15. API order book L2

```http
GET /api/v1/market-data/books/{symbol}?depth=10
```

`depth` mặc định là 10.

Engine chỉ chấp nhận:

```text
1 <= depth <= 100
```

Response:

```json
{
  "symbol": "AAPL",
  "sequence": 8,
  "bids": [
    {
      "price": 1000000,
      "quantity": 20,
      "orderCount": 3
    }
  ],
  "asks": [
    {
      "price": 1001000,
      "quantity": 8,
      "orderCount": 1
    }
  ]
}
```

Thứ tự:

- Bids: giá cao xuống thấp.
- Asks: giá thấp lên cao.

Snapshot chỉ chứa tổng quantity và số order tại mỗi price level, không lộ từng order.

## 16. WebSocket market data

Endpoint:

```text
ws://localhost:8090/ws/market-data
```

Client không cần gửi subscribe message.

Khi place/cancel hoàn thành, gateway:

1. Lấy snapshot depth 10.
2. Serialize thành JSON.
3. Gửi cùng snapshot cho mọi socket đang kết nối.

Path WebSocket khác `/ws/market-data` bị reject.

Hiện chưa có:

- Subscribe theo symbol.
- Per-client depth.
- Authentication riêng cho WebSocket.
- Slow-consumer policy.
- Reliable resend/gap recovery.
- Multicast market data.

## 17. Binary TCP/SBE API

Mặc định tắt:

```properties
gateway.binary-tcp.enabled=false
```

Khi bật:

```text
TCP localhost:8091
```

### 17.1 Frame request

```text
+----------------------+----------------------+
| 4-byte length, BE    | SBE payload          |
+----------------------+----------------------+
```

- Length dùng network byte order do Vert.x `Buffer.getInt`.
- Payload tối thiểu 8 byte.
- Frame tối đa 4 KiB.
- Payload SBE dùng little-endian.

### 17.2 SBE header

```text
uint16 blockLength
uint16 templateId
uint16 schemaId
uint16 version
```

Giá trị hiện tại:

```text
schemaId = 1
version = 0
templateId = 1: NewOrder
templateId = 2: CancelOrder
```

### 17.3 NewOrder layout

| Offset body | Kiểu | Trường |
|---:|---|---|
| 0 | int64 | commandId |
| 8 | int64 | accountId |
| 16 | int64 | price |
| 24 | int64 | quantity |
| 32 | uint8 | side: 1 BUY, 2 SELL |
| 33 | char[12] | symbol |
| 45 | char[32] | clientOrderId |

### 17.4 Cancel layout

| Offset body | Kiểu | Trường |
|---:|---|---|
| 0 | int64 | commandId |
| 8 | int64 | accountId |
| 16 | char[12] | symbol |
| 28 | char[32] | clientOrderId |

### 17.5 Response

Response MVP:

```text
+----------------------+----------------------+
| 4-byte JSON length   | OrderResult JSON     |
+----------------------+----------------------+
```

Production nên thay JSON response bằng SBE `OrderResult/Execution`.

Frame lỗi hoặc decode lỗi làm gateway đóng TCP connection.

## 18. FIX adapter

`FixTradingApplication` hỗ trợ:

- `NewOrderSingle`.
- `OrderCancelRequest`.
- Trả `ExecutionReport`.

### 18.1 FIX NewOrderSingle mapping

| FIX field | Domain |
|---|---|
| `ClOrdID` | clientOrderId |
| `Account` | accountId |
| `Symbol` | symbol |
| `Side` | BUY/SELL |
| `Price` | price, nhân `10^4` |
| `OrderQty` | quantity |

Price phải chuyển chính xác sang `long`; nếu không exact thì reject format.

### 18.2 FIX cancel mapping

| FIX field | Domain |
|---|---|
| `OrigClOrdID` | clientOrderId cần hủy |
| `Account` | accountId |
| `Symbol` | symbol |

### 18.3 ExecutionReport mapping

Adapter trả:

- `OrderID`
- `ExecID`
- `ExecType`
- `OrdStatus`
- `ClOrdID`
- `Symbol`
- `Side`
- `LeavesQty`
- `CumQty`
- `AvgPx`

Status được map:

| Domain | FIX ExecType/OrdStatus |
|---|---|
| ACCEPTED | NEW |
| PARTIALLY_FILLED | PARTIAL_FILL/PARTIALLY_FILLED |
| FILLED | FILL/FILLED |
| CANCELED | CANCELED |
| REJECTED | REJECTED |

Lưu ý: repository chưa có QuickFIX/J acceptor configuration, session store,
logon credentials hoặc network listener. Adapter chưa tự mở FIX port.

## 19. Aeron transport

### 19.1 AeronCommandPublisher

Publisher:

1. Encode command vào direct buffer bằng `TradingSbeCodec`.
2. Gọi `ExclusivePublication.offer`.
3. Nếu backpressure, dùng `BackoffIdleStrategy`.
4. Retry tối đa 10 ms.
5. Quá timeout ném `AeronBackPressureException`.
6. Publication closed hoặc max position ném `IllegalStateException`.

### 19.2 AeronEngineAgent

Agent:

1. Poll subscription theo `fragmentLimit`.
2. Decode SBE command.
3. Gọi `TradingPort.submit` hoặc `cancel`.
4. Chuyển `OrderResult` cho `resultSink`.

Agent được thiết kế để chạy bằng Agrona `AgentRunner`, có thể pin vào CPU core.

### 19.3 Trạng thái tích hợp

Code transport đã compile và codec có round-trip test, nhưng:

- Gateway chưa tạo Aeron publication.
- Chưa có media driver launcher.
- Chưa có engine process launcher.
- Chưa encode response qua Aeron.
- Chưa bật Aeron Archive record/replay.

## 20. Kafka bridge từ gateway

Mặc định:

```properties
gateway.kafka.enabled=false
```

Khi bật:

```properties
gateway.kafka.bootstrap-servers=localhost:9092
gateway.kafka.outbox-dir=data/outbox
gateway.kafka.executions-topic=trading-executions        # mặc định
gateway.kafka.order-results-topic=trading-order-results  # mặc định
```

### 20.1 Tại sao bất đồng bộ

Matching request thread không gọi Kafka trực tiếp.

```text
OrderResult
    |
    v
FileOutbox.append (ghi file, chưa fsync)      <- request thread, không chạm mạng
    |
outbox-relay thread: sync() -> send batch -> chờ đủ ACK -> dời cursor
    |
Kafka producer
```

Trước giai đoạn 5 của Ledgerline, đây là `ArrayBlockingQueue` trong bộ nhớ + `send` fire-and-forget: queue đầy thì bỏ kết quả, crash thì mất cả queue. Nay mọi kết quả nằm trong file trước khi `publish` trả về; xem [docs/exchange/01-outbox.md](../docs/exchange/01-outbox.md).

Producer config:

- `acks=all`
- `enable.idempotence=true`
- `compression.type=lz4`

### 20.2 Topic

Mỗi `OrderResult`:

```text
topic: trading-order-results
key: clientOrderId
value: OrderResult JSON
```

Mỗi execution:

```text
topic: trading-executions
key: symbol
value: Execution JSON
```

Nếu Kafka chết: kết quả dồn trong outbox (không mất), relay thử lại với backoff 0,1 → 5 s.

Nếu ghi outbox lỗi (đĩa đầy):

- Request matching vẫn hoàn thành.
- Counter `rejectedPublishes` tăng.
- Gateway ghi error log; cần replay từ journal.

Thiết kế mục tiêu là replay từ Aeron Archive, nhưng Archive chưa được nối. Trong
trạng thái hiện tại, queue overflow có thể làm mất downstream event.

## 21. Spring back office

Base URL:

```text
http://localhost:8082
```

Back office là Spring Modulith với các module:

- `wallet`
- `risk`
- `outbox`
- `reporting`

## 22. Wallet API

### 22.1 Mở wallet

```http
POST /admin/v1/wallets/{accountId}/{currency}
```

Ví dụ:

```http
POST /admin/v1/wallets/101/USD
```

Response HTTP 201:

```json
{
  "accountId": 101,
  "currency": "USD",
  "available": 0,
  "reserved": 0
}
```

Insert dùng `ON CONFLICT DO NOTHING`, vì vậy gọi lại không tạo wallet trùng.

### 22.2 Deposit

```http
POST /admin/v1/wallets/{accountId}/{currency}/deposit
Content-Type: application/json
```

```json
{
  "amount": 100000000,
  "reference": "BANK-TRANSFER-001"
}
```

Luồng transaction:

1. `SELECT ... FOR UPDATE` wallet row.
2. Kiểm tra amount dương.
3. Cộng vào `available` bằng `Math.addExact`.
4. Update balance và tăng version.
5. Ghi `ledger_entries` loại `DEPOSIT`.
6. Ghi `FundsDeposited` vào `outbox_events`.
7. Commit toàn bộ cùng transaction.

### 22.3 Reserve

```http
POST /admin/v1/wallets/{accountId}/{currency}/reserve
```

```json
{
  "amount": 5000000,
  "reference": "buy-1001"
}
```

Luồng:

```text
available -= amount
reserved  += amount
```

Nếu `available < amount`, ném `InsufficientFundsException`.

Transaction đồng thời:

- Update wallet.
- Ghi ledger `RESERVE`.
- Ghi outbox `FundsReserved`.

### 22.4 Release

```http
POST /admin/v1/wallets/{accountId}/{currency}/release
```

```json
{
  "amount": 2000000,
  "reference": "buy-1001"
}
```

Luồng:

```text
reserved  -= amount
available += amount
```

Không thể release lớn hơn reserved.

### 22.5 Đọc wallet

```http
GET /admin/v1/wallets/{accountId}/{currency}
```

Response:

```json
{
  "accountId": 101,
  "currency": "USD",
  "available": 95000000,
  "reserved": 5000000
}
```

### 22.6 Wallet invariant

Database và domain cùng đảm bảo:

```text
available >= 0
reserved >= 0
amount > 0
```

Reserve/release không thay đổi tổng:

```text
available + reserved
```

Deposit làm tổng tăng.

`settleDebit` đã có trong policy nhưng chưa được expose qua API/service flow.

## 23. Risk service

Risk rule hiện tại:

```text
Mỗi account được reserve tối đa 1,000,000 cổ phiếu của một symbol mỗi ngày UTC.
```

`RiskService.reserveDailyQuantity`:

1. Kiểm tra quantity dương.
2. Lấy trading day theo UTC.
3. Tạo row nếu chưa có.
4. Lock row bằng `FOR UPDATE`.
5. Cộng quantity bằng `Math.addExact`.
6. Nếu vượt limit, ném `RiskLimitExceededException`.
7. Update daily quantity.

Hiện chưa có HTTP endpoint và chưa được gọi từ API đặt lệnh.

## 24. Transactional outbox

Wallet transaction không gửi Kafka trực tiếp. Nó ghi event vào bảng:

```text
outbox_events
```

`OutboxPublisher` chạy mỗi 250 ms:

1. Chọn tối đa 100 event chưa publish.
2. Dùng `FOR UPDATE SKIP LOCKED`.
3. Gửi event đến `backoffice-events`.
4. Chờ Kafka future hoàn thành.
5. Set `published_at = now()`.

Ưu điểm:

- Wallet update và event insert cùng database transaction.
- Không có tình huống commit wallet nhưng quên tạo event.
- Nhiều publisher instance có thể chia batch nhờ `SKIP LOCKED`.

Giới hạn hiện tại:

- Mark-published và Kafka send không phải một distributed transaction.
- Consumer phải idempotent vì event có thể gửi lặp khi process crash giữa send và update.

## 25. Reporting consumer

Consumer:

```text
topic: trading-order-results
group: backoffice-order-projection
```

Luồng:

1. Parse `OrderResult`.
2. Bỏ qua result rejected hoặc `orderId=0`.
3. Upsert `orders_read_model`.
4. Chỉ update khi sequence mới lớn hơn `last_sequence`.
5. Insert từng execution.
6. Execution trùng ID bị bỏ qua bằng `ON CONFLICT DO NOTHING`.

Điều này tạo tính idempotent cơ bản.

## 26. Kafka Streams market data

Input:

```text
trading-executions
```

Output:

```text
market-data-candles-1m
```

Luồng:

```mermaid
flowchart LR
    E[Execution JSON] --> K[Key lại theo symbol]
    K --> G[Group by symbol]
    G --> W[Window cố định 1 phút]
    W --> A[Aggregate OHLCV]
    A --> O[market-data-candles-1m]
```

Window:

```text
TimeWindows.ofSizeWithNoGrace(1 phút)
```

Không có grace period nên event đến muộn sau khi window đóng không được chấp nhận
theo mô hình window hiện tại.

### 26.1 Candle

```java
Candle(
    symbol,
    open,
    high,
    low,
    close,
    volume,
    trades
)
```

Execution đầu tiên:

- Open = High = Low = Close = execution price.
- Volume = execution quantity.
- Trades = 1.

Execution tiếp theo:

- Open giữ nguyên.
- High = max(high, price).
- Low = min(low, price).
- Close = price mới nhất.
- Volume cộng quantity.
- Trades tăng một.

Kafka Streams config dùng:

```text
processing.guarantee=exactly_once_v2
```

## 27. PostgreSQL schema

### 27.1 wallet_balances

Primary key:

```text
(account_id, currency)
```

Các trường:

- `available`
- `reserved`
- `version`

### 27.2 ledger_entries

Lưu audit:

- Account.
- Currency.
- Entry type.
- Amount.
- Reference.
- Created time.

### 27.3 daily_risk

Primary key:

```text
(account_id, symbol, trading_day)
```

### 27.4 outbox_events

Lưu:

- UUID.
- Aggregate type/ID.
- Event type.
- JSON payload.
- Created time.
- Published time.

### 27.5 orders_read_model

Reporting projection của order:

- Order/client/account.
- Symbol/side/price.
- Original/filled quantity.
- Status.
- Last sequence.

### 27.6 executions_read_model

Execution ID và sequence đều unique để chống insert trùng.

## 28. Luồng đầy đủ của một giao dịch mẫu

Giả sử:

1. Account 202 đặt SELL 4 AAPL giá 100.00.
2. Account 101 đặt BUY 10 AAPL giá 101.00.

### 28.1 SELL vào trước

```text
SELL không có bid để match
-> status ACCEPTED
-> asks[100.00] chứa quantity 4
```

### 28.2 BUY vào sau

```text
BUY 101.00 >= best ask 100.00
-> crossing
-> matched = min(10, 4) = 4
-> execution price = resting price 100.00
-> SELL remaining = 0, xóa khỏi asks
-> BUY remaining = 6
-> BUY status PARTIALLY_FILLED
-> thêm BUY 6 vào bids[101.00]
```

### 28.3 Kết quả downstream

- REST trả BUY result và execution.
- Query store lưu BUY result.
- WebSocket phát order book mới có bid 101.00 quantity 6.
- Nếu Kafka bật:
  - `trading-order-results` nhận BUY result.
  - `trading-executions` nhận execution.
- Back office upsert BUY read model.
- Kafka Streams cập nhật candle AAPL.

## 29. Luồng production mục tiêu có wallet và risk

Luồng đúng trong production nên là:

```mermaid
sequenceDiagram
    participant C as Client
    participant G as Gateway
    participant R as Risk state machine
    participant W as Wallet/position state
    participant S as Sequencer/Aeron Cluster
    participant M as Matching engine
    participant P as Projection/settlement

    C->>G: New order
    G->>R: Check/reserve daily risk
    R-->>G: Approved
    G->>W: Reserve cash hoặc position
    W-->>G: Reserved
    G->>S: Append NewOrderCommand
    S->>M: Deterministic command
    M-->>S: OrderResult + Execution
    S-->>G: Sequenced result
    S->>P: Execution stream
    P->>W: Settle filled amount
    P->>W: Release unused reservation khi fill/cancel
    G-->>C: Execution report
```

Để giữ deterministic và low latency, phiên bản cuối nên đưa risk/reservation state
quan trọng vào cùng replicated state machine hoặc một pre-trade service có protocol
atomic rõ ràng. Không nên gọi PostgreSQL đồng bộ giữa gateway và matching engine ở
mục tiêu microsecond latency.

## 30. Port và endpoint vận hành

| Thành phần | Port/path |
|---|---|
| Quarkus REST | `8080` |
| Quarkus health | `/q/health` |
| Quarkus metrics | `/q/metrics` |
| Vert.x WebSocket | `8090/ws/market-data` |
| Binary TCP | `8091`, mặc định tắt |
| Spring back office | `8082` |
| Spring Actuator | `8082/actuator/*` |
| Market-data processor | `8083` |
| PostgreSQL | `5432` |
| Kafka/Redpanda | `9092` |
| Redpanda metrics/admin | `9644` |
| Redis | `6379` |
| Toxiproxy API | `8474` |
| PostgreSQL proxy | `15432` |
| Kafka proxy | `19092` |
| Prometheus | `9090` |
| Grafana | `3000` |

## 31. Docker infrastructure

`compose.yml` tạo:

- PostgreSQL 17.
- Redpanda.
- Kafka topics.
- Redis.
- Toxiproxy.
- Prometheus.
- Grafana.

Khởi động core infrastructure:

```powershell
docker compose up -d postgres redpanda topic-init redis
```

Thêm observability:

```powershell
docker compose --profile observability up -d
```

## 32. Chạy ứng dụng

### 32.1 Build và test

Windows:

```powershell
.\mvnw.cmd clean verify
```

Linux/macOS:

```bash
./mvnw clean verify
```

### 32.2 Gateway

```powershell
.\mvnw.cmd -pl gateway-quarkus -am quarkus:dev
```

### 32.3 Back office

```powershell
.\mvnw.cmd -pl backoffice-spring -am spring-boot:run
```

### 32.4 Market data

```powershell
.\mvnw.cmd -pl market-data-processor -am spring-boot:run
```

### 32.5 Bật Kafka bridge

Có thể override:

```powershell
$env:GATEWAY_KAFKA_ENABLED='true'
```

Hoặc sửa Quarkus config/profile phù hợp.

## 33. Observability

Gateway có counters:

- `exchange.orders.accepted`
- `exchange.orders.rejected`

Prometheus scrape:

- Gateway `/q/metrics`.
- Back office `/actuator/prometheus`.
- Redpanda `/public_metrics`.

Nên bổ sung:

- Histogram end-to-end latency.
- Engine queue wait.
- Matching execution time.
- Disruptor remaining capacity.
- Kafka bridge queue size/rejected count.
- Sequence gap.
- Order book depth.
- Replay duration.
- Snapshot duration.
- GC pause/allocation rate.

## 34. Testing

### 34.1 Matching unit tests

Đã kiểm tra:

- Match tại giá resting order.
- Partial fill.
- FIFO trong cùng price level.
- Cancel xóa order.
- Không tái sử dụng client order ID.
- Replay tạo kết quả và book giống hệt.

### 34.2 Property testing

jqwik chạy 500 trường hợp ngẫu nhiên để kiểm tra:

```text
filled = min(buy quantity, sell quantity)
remaining = original - filled
tổng execution quantity = filled
```

### 34.3 SBE codec test

Round-trip:

- NewOrder encode/decode.
- CancelOrder encode/decode.

### 34.4 Quarkus integration test

Khởi động Quarkus test application và kiểm tra:

- Hai REST order crossing tạo execution.
- Quantity không hợp lệ bị HTTP 400.

### 34.5 Spring Modulith test

Kiểm tra module không có cycle hoặc dependency trái phép.

### 34.6 Wallet test

Kiểm tra:

- Reserve bảo toàn tổng available + reserved.
- Không thể reserve vượt available.

### 34.7 Kafka Streams topology test

Không cần broker thật. Test ba execution để xác nhận:

- Open.
- High.
- Low.
- Close.
- Volume.
- Trade count.

### 34.8 JMH

Benchmark `MatchingEngineBenchmark` đo crossing order.

Không được dùng con số JMH trên laptop/Windows để tuyên bố production throughput.

### 34.9 jcstress

Profile jcstress kiểm tra hai producer đồng thời submit qua Disruptor vẫn nhận hai
order ID tuần tự hợp lệ.

### 34.10 PIT mutation

Chạy:

```powershell
.\mvnw.cmd -pl matching-engine -Pmutation pitest:mutationCoverage
```

## 35. Gateway benchmark lab

Ba adapter dùng chung `BenchmarkHandler`:

| Adapter | Port |
|---|---:|
| Quarkus REST | 9101 |
| Raw Vert.x Web | 9102 |
| Spring WebFlux | 9103 |

Mục tiêu là so sánh framework HTTP, không so sánh ba business implementation khác nhau.

Khi benchmark:

- Chạy từng adapter riêng.
- Cùng payload.
- Cùng JVM flags.
- Cùng CPU affinity.
- Cùng warm-up.
- Cùng arrival rate.

## 36. Chaos testing

Toxiproxy hỗ trợ:

- PostgreSQL proxy `15432`.
- Kafka proxy `19092`.

Scripts:

- `infrastructure/chaos/create-proxies.ps1`
- `infrastructure/chaos/add-latency.ps1`

Kỳ vọng:

- Kafka/PostgreSQL lỗi không được làm matching engine ngừng xử lý.
- Back office không được âm thầm approve funds/risk khi database lỗi.
- Downstream có thể lag nhưng không thay đổi matching result.

## 37. High availability mục tiêu

Thiết kế mục tiêu:

- Ba Aeron Cluster voting nodes.
- Mỗi node có Aeron Archive.
- Một deterministic clustered service.
- Command log được replicate trước khi commit.
- Follower replay cùng input để có cùng state.
- Snapshot giảm thời gian recovery.
- Leader failure kích hoạt election.

Acceptance HA:

1. Submit command stream.
2. Ghi nhận committed sequence.
3. Kill leader.
4. Chờ leader mới.
5. Reconnect client.
6. Gửi lại correlation/client order ID.
7. Không được tạo duplicate execution.
8. Không được có sequence gap.
9. Snapshot hash giữa các node phải giống nhau.

Phần này mới có runbook và transport foundation, chưa có executable cluster node.

## 38. Các giới hạn và vấn đề cần sửa

### 38.1 Risk và wallet chưa nằm trong place-order flow

Đây là thiếu sót nghiệp vụ lớn nhất. Hiện client có thể đặt BUY mà không cần có tiền.

### 38.2 OrderQueryStore key chưa đủ

Query store dùng:

```text
clientOrderId
```

Trong khi engine uniqueness dùng:

```text
accountId + clientOrderId
```

Hai account dùng cùng clientOrderId có thể ghi đè query result trong gateway.

Nên đổi API/query key thành:

```text
(accountId, clientOrderId)
```

hoặc query bằng exchange `orderId`.

### 38.3 Resting order projection có thể stale

Khi incoming order khớp resting order, `OrderResult` hiện mô tả incoming order.
Execution chứa resting order ID nhưng gateway/back-office chưa tạo update result riêng
cho resting order.

Hậu quả:

- Resting order từng được lưu `ACCEPTED` có thể chưa chuyển sang `FILLED`.
- Reporting read model chưa phản ánh đầy đủ cả hai phía.

Cần phát `OrderStateChanged` cho từng affected order hoặc execution projection phải
cập nhật cả buy và sell order.

### 38.4 In-memory query store không bền vững

- Restart gateway mất orders/executions.
- Không phù hợp nhiều replica.
- Không pagination.

Production nên query từ read model database/cache.

### 38.5 Kafka overflow chưa có replay thật

Code ghi log “archive replay required” nhưng Archive chưa nối. Cần:

- Persist sequence range bị thiếu.
- Archive reader.
- Idempotent republisher.

### 38.6 FIX server chưa hoàn chỉnh

Cần thêm:

- Acceptor.
- Session settings.
- Persistent sequence store.
- Logon/auth.
- Resend request/gap handling.
- FIX dictionary validation.

### 38.7 Binary TCP response vẫn là JSON

Production cần SBE response và correlation ID.

### 38.8 WebSocket chưa xử lý slow consumer

`writeTextMessage` hiện không có per-client queue/backpressure policy. Client chậm có
thể gây memory pressure.

### 38.9 Rate limiter chưa distributed

Nhiều gateway replica làm effective limit tăng theo số replica.

### 38.10 Security còn tối giản

API key chưa đủ cho sàn giao dịch. Cần:

- TLS/mTLS.
- OAuth2/JWT.
- Broker/account authorization.
- KYC status.
- Audit log.
- Secret rotation.
- DDoS/WAF controls.

### 38.11 Product master chưa có

Chưa validate:

- Symbol có được niêm yết không.
- Tick size.
- Lot size.
- Trading hours.
- Trading halt.
- Currency.

### 38.12 Settlement chưa hoàn chỉnh

Cần xử lý:

- Debit reserved cash.
- Credit seller cash.
- Debit seller position.
- Credit buyer position.
- Fees.
- Release unused reservation.
- Reconciliation.

## 39. Thứ tự phát triển tiếp theo

### Giai đoạn A: hoàn thiện correctness nghiệp vụ

1. Thêm product master.
2. Tạo pre-trade orchestration cho risk + funds/position reservation.
3. Phát state change cho cả incoming và resting order.
4. Hoàn thiện settlement.
5. Chuyển query API sang PostgreSQL read model.
6. Thêm pagination/filter.

### Giai đoạn B: tách process low-latency

1. Tạo engine runtime process.
2. Gateway dùng Aeron publication.
3. Engine trả result qua Aeron egress.
4. Bật Aeron Archive.
5. Thêm sequence gap/replay.
6. Chuyển binary response sang SBE.

### Giai đoạn C: HA

1. Implement `ClusteredService`.
2. Snapshot/restore toàn bộ books, order IDs và sequence.
3. Chạy ba voting nodes.
4. Thêm cluster client trong gateway.
5. Failover và duplicate-command tests.

### Giai đoạn D: performance

1. Primitive maps/collections.
2. Pre-allocation/pooling được đo bằng JMH.
3. CPU affinity.
4. Busy-spin phù hợp.
5. JFR, HdrHistogram và flame graph.
6. So sánh G1/ZGC/Shenandoah.
7. Chạy benchmark trên dedicated Linux host.

## 40. Tóm tắt luồng quan trọng nhất

### Luồng MVP đang chạy

```text
REST/FIX/TCP
  -> Quarkus/Vert.x adapter
  -> rate limit
  -> TradingPort
  -> Disruptor single writer
  -> deterministic matching engine
  -> in-memory order book
  -> OrderResult
  -> in-memory query store
  -> WebSocket snapshot
  -> optional async Kafka
  -> reporting + candles
```

### Luồng production mục tiêu

```text
Client
  -> authenticated gateway
  -> deterministic risk/funds reservation
  -> Aeron Cluster replicated command log
  -> matching engine
  -> sequenced executions
  -> archive/replay
  -> Kafka downstream
  -> settlement/reporting/market data
```

Điểm cốt lõi của thiết kế là: **matching decision không phụ thuộc database, Redis
hoặc Kafka; mọi state mutation quan trọng phải được tuần tự hóa và replay được**.
