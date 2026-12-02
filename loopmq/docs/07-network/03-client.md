# TCP Client (Producer/Consumer Side)

## Muc tieu
Dong goi ket noi den broker va cung cap request-response API an toan cho multi-thread.

## Chuc nang
- Bootstrap tu danh sach broker.
- Tu dong reconnect khi mat ket noi.
- Deadline timeout cho moi request.
- Correlation id de map response dung future.

## API
```cpp
class BrokerClient {
 public:
  Result<Response, ErrorCode> Send(const Request& req, std::chrono::milliseconds timeout);
  void Connect();
  void Close();
};
```

## Retry policy
- Retry cho loi network transient va `NotLeader`.
- Refresh metadata truoc retry produce.

## Testing
- Broker restart trong luc dang send.
- Timeout handling.
- In-order response map theo correlation id.
