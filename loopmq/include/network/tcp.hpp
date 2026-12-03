#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <string>
#include <mutex>
#include <thread>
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
//  TcpServer — listens for connections, dispatches to handler
// ============================================================

/// Handler function: receives (payload, payload_len) and returns response bytes.
using RequestHandler = std::function<std::vector<uint8_t>(const uint8_t*, std::size_t)>;

class TcpServer {
  public:
    TcpServer() = default;
    ~TcpServer();

    /// Start listening on host:port. handler is called for each request.
    bool Start(const std::string& host, int port, RequestHandler handler);

    /// Stop listening and close all connections.
    void Stop();

    bool IsRunning() const { return running_.load(); }

  private:
    void AcceptLoop();
    void HandleClient(SocketHandle client_sock);

    SocketHandle listen_sock_ = kInvalidSocket;
    std::atomic<bool> running_{false};
    std::thread accept_thread_;
    RequestHandler handler_;
    std::vector<std::thread> client_threads_;

    // Open client sockets, so Stop() can shutdown() them and wake threads
    // blocked in recv(). Without this Stop() joins a thread that never ends.
    std::mutex clients_mu_;
    std::vector<SocketHandle> client_socks_;
};

}  // namespace mq
