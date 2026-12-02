# Sàn Giao Dịch Chứng Khoán Hiệu Năng Cao (Multi-framework Java Stock Exchange)

Dự án này là một mô phỏng sàn giao dịch cổ phiếu thực tế, phân tách rõ ràng luồng giao dịch yêu cầu độ trễ thấp (**Trading Hot Path**) khỏi các nghiệp vụ quản trị doanh nghiệp/back-office (**Enterprise Back-office Workloads**). Hệ thống được cải tiến toàn diện hướng tới production-ready, đáp ứng các tiêu chuẩn kỹ thuật nghiêm ngặt của một hệ thống tài chính chuyên nghiệp.

---

## 🚀 Đặc Điểm Nổi Bật & Kiến Trúc Hệ Thống

Hệ thống được thiết kế với hai phân vùng nghiệp vụ biệt lập:
1. **Trading Hot Path (Luồng Nóng Giao Dịch)**: Xử lý các yêu cầu khớp lệnh (matching) cực nhanh, bất biến (deterministic), tối ưu hóa cấp phát bộ nhớ (low-allocation). Hoàn toàn không gọi database, Redis, Kafka hay bất kỳ Spring bean nào trong vòng lặp khớp lệnh.
2. **Business & Reporting Path (Nghiệp Vụ Back-office)**: Quản lý ví (wallet), sổ cái (ledger), kiểm soát rủi ro (risk limit), bù trừ thanh toán (settlement), transactional outbox và cơ sở dữ liệu báo cáo (reporting database).

```mermaid
flowchart TD
    Client[Retail Client] -->|REST JSON| Gateway
    WSClient[Market Data Client] -->|WebSocket| Gateway
    BinaryClient[Binary Client] -->|SBE TCP| Gateway
    FixClient[Institutional Client] -->|FIX| FixAdapter

    subgraph Edge["gateway-quarkus (Port 8080/8090/8091)"]
        Gateway[Quarkus REST + Vert.x]
        Auth[JWT / API Key Filter]
        RateLimit[Redis Sliding-Window Rate Limiter]
        QueryStore[In-Memory Query Store]
        WSHub[WebSocket Market-Data Hub]
        KafkaBridge[Bounded Async Kafka Bridge]
        FixAdapter[QuickFIX/J Adapter]
    end

    Gateway --> Auth
    Auth --> RateLimit
    RateLimit --> TradingPort
    FixAdapter --> TradingPort

    subgraph Core["matching-engine (Disruptor)"]
        TradingPort[TradingPort]
        Disruptor[LMAX Disruptor Ring Buffer]
        Engine[Deterministic Matching Engine]
        Books[In-memory Doubly Linked List Order Books]
    end

    TradingPort --> Disruptor
    Disruptor --> Engine
    Engine --> Books

    Engine --> QueryStore
    Engine --> WSHub
    Engine --> KafkaBridge

    KafkaBridge -->|trading-order-results| Kafka[(Redpanda/Kafka)]
    KafkaBridge -->|trading-executions| Kafka

    Kafka --> Reporting[Spring Reporting Consumer]
    Kafka --> Streams[Kafka Streams OHLCV]
    Streams -->|market-data-candles-1m| Kafka

    subgraph Backoffice["backoffice-spring (Port 8082)"]
        Wallet[Wallet Service]
        Risk[Risk Service]
        Settlement[Settlement Service]
        Outbox[Transactional Outbox]
        Reporting
    end

    Wallet --> Postgres[(PostgreSQL)]
    Risk --> Postgres
    Settlement --> Postgres
    Outbox --> Postgres
    Reporting --> Postgres
    Redis[(Redis Cache)] <--> Wallet
    Redis <--> RateLimit
    Outbox -->|backoffice-events| Kafka
```

---

## 🛠️ Công Nghệ Sử Dụng (Tech Stack)

- **Ngôn ngữ**: Java 21 (LTS)
- **Edge Gateway**: Quarkus 3.x, Vert.x (WebSocket, TCP/SBE, REST)
- **Back-office**: Spring Boot 3.x & Spring Modulith
- **Khớp lệnh**: Java thuần (Low-latency/No-framework) với LMAX Disruptor
- **Message Broker**: Redpanda / Apache Kafka, Kafka Streams
- **Database & Cache**: PostgreSQL (với Flyway migrations), Redis (Lettuce client)
- **Transport & Codec**: Aeron, Agrona, Simple Binary Encoding (SBE), QuickFIX/J (FIX Protocol)
- **CI/CD & DevOps**: GitHub Actions, Docker Compose, Prometheus, Grafana
- **Testing**: JUnit 5, AssertJ, Jqwik (Property-based test), Pitest (Mutation test), Jcstress (Concurrency validation), Testcontainers

---

## 📁 Cấu Trúc Dự Án (Project Modules)

Dự án bao gồm các module Maven chính sau:
* **`contracts`**: Chứa các domain commands, events, enums và schema SBE (Simple Binary Encoding).
* **`matching-engine`**: Nhân khớp lệnh Price-Time Priority FIFO, Disruptor adapter, replay test và JMH benchmark.
* **`aeron-transport`**: Bộ mã hóa SBE và bộ phát/nhận low-latency thông qua Aeron.
* **`gateway-quarkus`**: REST API, Vert.x WebSocket (phát dữ liệu thị trường) và TCP Server (nhận SBE binary), QuickFIX/J adapter, rate limiter, JWT validation.
* **`backoffice-spring`**: Wallet, Ledger, Risk counter, Settlement engine, Transactional Outbox, Spring Security JWT/RSA, Redis cache, Flyway migrations.
* **`market-data-processor`**: Ứng dụng Kafka Streams tính toán nến OHLCV 1 phút từ các execution events.
* **`gateway-benchmark-lab`**: Nơi benchmark hiệu năng so sánh Quarkus REST, Vert.x và Spring WebFlux.

---

## 💎 Các Tính Năng Đã Triển Khai (Production-Ready Enhancements)

Hệ thống đã được nâng cấp toàn diện với các tính năng doanh nghiệp chuyên nghiệp:

### 1. Cơ Chế Khóa Bi Quan Cải Tiến (Pessimistic Locking Strategies)
* Áp dụng **`SELECT ... FOR UPDATE NOWAIT`** cho các tác vụ quan trọng (reserve funds, settle debit/credit) nhằm mục tiêu **fail-fast**, trả lỗi ngay lập tức (`409 Conflict`) cho client thay vì để luồng kết nối chờ vô hạn khi xảy ra tranh chấp dữ liệu lớn.
* Sử dụng **`SELECT ... FOR UPDATE SKIP LOCKED`** cho các tiến trình lô (batch processing) để tránh khóa chéo và tăng độ thông suốt.
* Triển khai **retry logic** thông qua `@Retryable` cho `PessimisticLockingException` (tối đa 3 lần, backoff 100ms), nâng cao tính phục hồi của hệ thống.
* Log chi tiết lỗi chiếm giữ khóa phục vụ tracing và auditing.

### 2. Pre-Trade Orchestration (Kiểm Soát Trước Giao Dịch)
* Để đảm bảo tính toàn vẹn tài sản, Gateway sẽ gọi đồng bộ sang Back-office thực hiện kiểm tra hạn mức rủi ro (Risk check) và phong tỏa số dư (Wallet reserve) **trước khi** đưa lệnh vào Matching Engine.
* Tích hợp **Circuit Breaker** (MicroProfile Fault Tolerance) cho REST client: tự động reject lệnh của khách hàng nếu service Back-office gặp sự cố (down), bảo vệ hệ thống khỏi domino failure.
* Tự động hoàn trả số dư (release funds/risk allocation) nếu lệnh bị Matching Engine từ chối (reject) hoặc bị cancel.

### 3. Settlement Service & Position Management (Bù Trừ Thanh Toán)
* Tiến trình **Post-Trade Settlement** chạy bất đồng bộ từ Kafka topic `trading-executions`.
* Đảm bảo tính nhất quán bằng cách khóa ví của cả người mua và người bán trong cùng một transaction theo **thứ tự tăng dần của Account ID** nhằm loại bỏ hoàn toàn nguy cơ **Deadlock**.
* Lưu trữ lịch sử giao dịch qua Settlement Journal, quản lý vị thế (Position average cost) và tự động khấu trừ phí giao dịch.
* Xử lý trùng lặp lệnh (idempotency) dựa trên `executionId` độc nhất của matching engine phát ra.

### 4. Bảo Mật Spring Security & OWASP Standards
* Thay thế API key demo bằng cấu hình **Spring Security JWT** sử dụng cặp khóa bất đối xứng **RSA-256 (Private/Public Key)**.
* Phân quyền chặt chẽ dựa trên các vai trò: `ROLE_TRADER`, `ROLE_ADMIN`, `ROLE_SYSTEM`.
* Tích hợp các OWASP Security Headers (X-Frame-Options, HSTS, X-Content-Type-Options) tại Gateway và Back-office.
* Sử dụng thuật toán so khớp không đổi thời gian (`MessageDigest.isEqual`) để ngăn chặn tấn công timing side-channel khi kiểm tra API key.

### 5. Tích Hợp Redis Caching & Distributed Rate Limiting
* **Distributed Rate Limiting**: Sử dụng thuật toán Sliding Window với Lua script chạy trực tiếp trên Redis để giới hạn tần suất gửi lệnh của từng account trên nhiều gateway replicas.
* **JWT Blacklist**: Lưu trữ danh sách các token đã logout vào Redis với thời gian hết hạn (TTL) tự động.
* **Cache Balance**: Cache số dư khả dụng (available balance) của ví, tự động invalidate khi có cập nhật số dư.
* Cấu hình Redis connection pool (Lettuce) hiệu năng cao.

### 6. Pipeline CI/CD Toàn Diện & Docker hóa
* Cấu hình file GitHub Actions `.github/workflows/ci.yml` chạy tự động qua 6 giai đoạn:
  1. `lint` (Checkstyle, SpotBugs)
  2. `test` (Unit tests + Property tests)
  3. `integration-test` (sử dụng Testcontainers khởi chạy Postgres, Kafka, Redis)
  4. `security-scan` (OWASP Dependency Check, Trivy image scan)
  5. `build` (tạo layered JAR cho Spring và build Docker images)
  6. `deploy-staging` (tự động triển khai lên môi trường staging)
* Multi-stage Dockerfiles tối ưu dung lượng ảnh chạy, chạy dưới user non-root để đảm bảo an toàn.

---

## 🚀 Hướng Dẫn Chạy Dự Án

### 1. Yêu Cầu Hệ Thống
* Java 21 LTS hoặc cao hơn
* Maven 3.9+
* Docker & Docker Compose

### 2. Khởi Chạy Cơ Sở Hạ Tầng (Infrastructure)
Khởi động Postgres, Redpanda (Kafka), Redis, và khởi tạo các topic cần thiết:
```bash
docker compose up -d postgres redpanda topic-init redis
```

### 3. Build Dự Án và Chạy Test
```bash
mvn clean verify
```

### 4. Khởi Chạy Các Service
* **Gateway (Quarkus)**:
  ```bash
  mvn -pl gateway-quarkus -am quarkus:dev
  ```
  REST API lắng nghe tại cổng `8080`, WebSocket tại `8090`, TCP Server tại `8091`.

* **Back-office (Spring Boot)**:
  ```bash
  mvn -pl backoffice-spring spring-boot:run
  ```
  Spring Boot REST API lắng nghe tại cổng `8082`.

* **Market Data Processor (Kafka Streams)**:
  ```bash
  mvn -pl market-data-processor exec:java -Dexec.mainClass="dev.stockexchange.marketdata.MarketDataApplication"
  ```

### 5. Gửi Lệnh Demo qua REST API
Sử dụng curl để gửi lệnh (mặc định môi trường dev tắt JWT auth để dễ dàng test nhanh):
* **Gửi lệnh MUA (Buy order)**:
  ```bash
  curl -X POST http://localhost:8080/api/v1/orders \
    -H 'Content-Type: application/json' \
    -d '{"clientOrderId":"buy-1","accountId":1,"symbol":"AAPL","side":"BUY","price":10000,"quantity":10}'
  ```

* **Gửi lệnh BÁN (Sell order)**:
  ```bash
  curl -X POST http://localhost:8080/api/v1/orders \
    -H 'Content-Type: application/json' \
    -d '{"clientOrderId":"sell-1","accountId":2,"symbol":"AAPL","side":"SELL","price":9990,"quantity":4}'
  ```

Lệnh sẽ được so khớp ngay lập tức. Kết quả sẽ được ghi nhận vào PostgreSQL và cập nhật số dư/vị thế của các tài khoản sau khi settlement hoàn tất.

---

## 🛡️ Kiểm Thử Chuyên Sâu (Advanced Verification)

Hệ thống được kiểm thử với độ phủ cao bằng nhiều công nghệ tiên tiến:
* **Mutation Testing** (Kiểm thử đột biến cho matching core):
  ```bash
  mvn -pl matching-engine -Pmutation pitest:mutationCoverage
  ```
* **JCStress Testing** (Kiểm tra tương tranh luồng):
  ```bash
  mvn -pl matching-engine -Pjcstress test
  ```
* **Pessimistic Lock Concurrency Test**: Các testcase kiểm tra tương tranh khóa bi quan (ví dụ: 10 threads đồng thời rút tiền từ cùng một ví) được lập trình để đảm bảo tính bất biến bảo toàn tài sản.
  ```bash
  mvn -pl backoffice-spring test -Dtest=WalletPolicyTest
  ```
