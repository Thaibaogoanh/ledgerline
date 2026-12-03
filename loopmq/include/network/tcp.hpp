#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <string>
#include <memory>
#include <mutex>
#include <thread>
#include <unordered_map>
#include <vector>

namespace mq {

/// Platform-independent socket type
#ifdef _WIN32
using SocketHandle = uintptr_t;  // SOCKET is UINT_PTR on Windows
constexpr SocketHandle kInvalidSocket = ~static_cast<SocketHandle>(0);
#else
using SocketHandle = int;
constexpr SocketHandle kInvalidSocket = -1;
#endif

/// Initialize platform networking (Winsock on Windows). Call once.
bool NetInit();
/// Cleanup platform networking.
void NetCleanup();
/// Close a socket.
void NetClose(SocketHandle sock);

// ============================================================
//  TcpClient — connects to a broker, sends requests, receives responses
// ============================================================
class TcpClient {
  public:
    TcpClient() = default;
    ~TcpClient();

    /// Connect to host:port. Returns true on success.
    bool Connect(const std::string& host, int port);

    /// Close the connection.
    void Close();

    bool IsConnected() const { return sock_ != kInvalidSocket; }

    /// Send a length-prefixed frame (already framed by FrameMessage).
    bool SendFrame(const std::vector<uint8_t>& frame);

    /// Receive a length-prefixed frame.
    /// Returns the payload (without the 4-byte length prefix).
    bool RecvFrame(std::vector<uint8_t>& out);

  private:
    bool SendAll(const uint8_t* data, std::size_t len);
    bool RecvAll(uint8_t* buf, std::size_t len);

    SocketHandle sock_ = kInvalidSocket;
};

// ============================================================
//  TcpServer — ONE thread, an event loop over non-blocking sockets
// ============================================================
//
//  Phase 3 had one thread per connection, each blocked in recv(). This
//  server has one thread that owns every socket:
//
//    loop:
//      timeout = time until the earliest timer (long-poll deadlines)
//      Poller::Wait(timeout)              epoll_wait / WSAPoll
//      for each ready socket:
//        listen socket  -> accept() until EAGAIN
//        wake-up socket -> drain it (another thread Post()ed work)
//        client socket  -> recv() into its buffer, cut out complete frames,
//                          send() pending output
//      run Post()ed tasks, run due timers
//
//  A handler does NOT have to answer immediately: it receives a ConnId and
//  calls Respond(conn, bytes) later — after the storage thread has fsynced a
//  Produce (group commit), or when data arrives for a parked long-poll
//  Fetch. Nothing blocks the loop while waiting.
//
//  Ordering: each connection has at most ONE request in flight. While it is
//  being served the connection is "muted" (read interest off), so further
//  frames stay in the kernel buffer (TCP back-pressure). Responses therefore
//  leave in request order, which clients rely on (Kafka does the same).
//
//  ConnIds are never reused (64-bit counter), unlike fd numbers: a late
//  Respond() for a connection that closed meanwhile finds nothing and is
//  dropped, it can never reach a new connection that got the same fd.

using ConnId = uint64_t;
using TimerId = uint64_t;

/// Called on the loop thread with one complete request frame (payload without
/// the 4-byte length). The handler must eventually call Respond(conn, ...)
/// exactly once, on the loop thread (directly or via Post / a timer).
using FrameHandler = std::function<void(ConnId conn, std::vector<uint8_t>&& payload)>;

class Poller;

class TcpServer {
  public:
    TcpServer();
    ~TcpServer();
    TcpServer(const TcpServer&) = delete;
    TcpServer& operator=(const TcpServer&) = delete;

    /// Bind, listen and start the loop thread. Port 0 picks a free port
    /// (see Port()).
    bool Start(const std::string& host, int port, FrameHandler handler);

    /// Stop the loop, close every connection. Responses not sent yet are
    /// dropped (their clients see the connection close).
    void Stop();

    bool IsRunning() const { return running_.load(); }

    /// Port actually bound (useful with port 0).
    int Port() const { return bound_port_; }

    // ---- loop thread only ----

    /// Queue a framed response and un-mute the connection. No-op if the
    /// connection is gone.
    void Respond(ConnId conn, std::vector<uint8_t> framed);

    /// Run fn on the loop thread after delay_ms. Returns an id for CancelTimer.
    TimerId AddTimer(int delay_ms, std::function<void()> fn);
    void CancelTimer(TimerId id);

    // ---- any thread ----

    /// Run fn on the loop thread soon (wakes the loop if it is waiting).
    /// Dropped if the server is stopped.
    void Post(std::function<void()> fn);

    /// Name of the readiness API in use: "epoll", "WSAPoll" or "poll".
    static const char* Backend();

    struct Stats {
        uint64_t accepted = 0;
        uint64_t requests = 0;
        uint64_t loop_iterations = 0;
        uint64_t wakeups = 0;  // times another thread had to wake the loop
    };
    Stats GetStats() const;

  private:
    struct Conn;
    struct Timer;

    void Loop();
    void AcceptAll();
    void OnConnEvent(Conn& c, bool readable, bool writable, bool error);
    void ReadAvailable(Conn& c);
    void Dispatch(Conn& c);
    void FlushOut(Conn& c);
    void UpdateInterest(Conn& c);
    void MarkClosing(Conn& c);
    void ReapClosed();
    void RunPosted();
    void RunTimers();
    int NextTimeoutMs() const;
    void Wake();
    void DrainWake();
    void CloseAll();

    std::unique_ptr<Poller> poller_;
    SocketHandle listen_sock_ = kInvalidSocket;
    SocketHandle wake_read_ = kInvalidSocket;   // eventfd on Linux (read == write)
    SocketHandle wake_write_ = kInvalidSocket;
    int bound_port_ = 0;
    std::atomic<bool> running_{false};
    std::thread loop_thread_;
    FrameHandler handler_;

    // Loop-thread state.
    std::unordered_map<ConnId, std::unique_ptr<Conn>> conns_;
    std::unordered_map<SocketHandle, ConnId> by_sock_;
    std::vector<ConnId> closing_;
    ConnId next_conn_id_ = 0;
    std::vector<Timer> timer_heap_;
    std::unordered_map<TimerId, std::function<void()>> timer_fns_;
    TimerId next_timer_id_ = 0;

    // Cross-thread queue.
    std::mutex post_mu_;
    std::vector<std::function<void()>> posted_;
    std::atomic<bool> wake_pending_{false};

    std::atomic<uint64_t> stat_accepted_{0};
    std::atomic<uint64_t> stat_requests_{0};
    std::atomic<uint64_t> stat_iterations_{0};
    std::atomic<uint64_t> stat_wakeups_{0};
};

}  // namespace mq
