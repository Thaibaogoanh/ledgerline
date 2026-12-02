# TCP Server (Broker Side)

## Muc tieu
Nhan request tu nhieu client dong thoi va route den handler tuong ung.

## Kien truc de xuat
- Acceptor thread: accept socket moi.
- I/O workers: read frame + write response.
- Request dispatcher: map `api_key -> handler`.

## API
```cpp
class NetworkServer {
 public:
  void Start();
  void Stop();
  void RegisterHandler(ApiKey key, HandlerFn fn);
};
```

## Implementation notes
- Non-blocking sockets + epoll (Linux) hoac io_uring/Asio.
- Frame decoder: read du `total_len` truoc.
- Backpressure: neu queue day, tra `ServerBusy`.

## Reliability
- Socket timeout.
- Max connections.
- Graceful shutdown: stop accept, drain in-flight requests.

## Testing
- 1k concurrent client connections.
- Partial read/write frames.
- Malformed packets.
