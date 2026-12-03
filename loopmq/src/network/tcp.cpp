#include "network/tcp.hpp"

#include <algorithm>
#include <cstring>

#include "common/logger.hpp"

// ============================================================
//  Platform-specific includes
// ============================================================
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#pragma comment(lib, "ws2_32.lib")
#else
#include <arpa/inet.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

namespace mq {

// ============================================================
//  Platform init/cleanup
// ============================================================

bool NetInit() {
#ifdef _WIN32
    WSADATA wsa;
    int result = WSAStartup(MAKEWORD(2, 2), &wsa);
    if (result != 0) {
        MQ_LOG_ERROR("WSAStartup failed: %d", result);
        return false;
    }
    MQ_LOG_DEBUG("Winsock initialized");
#endif
    return true;
}

void NetCleanup() {
#ifdef _WIN32
    WSACleanup();
#endif
}

void NetClose(SocketHandle sock) {
    if (sock == kInvalidSocket) return;
#ifdef _WIN32
    closesocket(static_cast<SOCKET>(sock));
#else
    close(sock);
#endif
}

// ============================================================
//  TcpClient
// ============================================================

TcpClient::~TcpClient() {
    Close();
}

bool TcpClient::Connect(const std::string& host, int port) {
    Close();

    auto s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
#ifdef _WIN32
    if (s == INVALID_SOCKET) {
#else
    if (s < 0) {
#endif
        MQ_LOG_ERROR("socket() failed");
        return false;
    }

    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_port = htons(static_cast<uint16_t>(port));
    inet_pton(AF_INET, host.c_str(), &addr.sin_addr);

    if (connect(s, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
        MQ_LOG_ERROR("connect() to %s:%d failed", host.c_str(), port);
        NetClose(static_cast<SocketHandle>(s));
        return false;
    }

    sock_ = static_cast<SocketHandle>(s);
    MQ_LOG_DEBUG("Connected to %s:%d", host.c_str(), port);
    return true;
}

void TcpClient::Close() {
    if (sock_ != kInvalidSocket) {
        NetClose(sock_);
        sock_ = kInvalidSocket;
    }
}

bool TcpClient::SendAll(const uint8_t* data, std::size_t len) {
    std::size_t sent = 0;
    while (sent < len) {
        auto n = send(static_cast<int>(sock_),
                      reinterpret_cast<const char*>(data + sent),
                      static_cast<int>(len - sent), 0);
        if (n <= 0) return false;
        sent += static_cast<std::size_t>(n);
    }
    return true;
}

bool TcpClient::RecvAll(uint8_t* buf, std::size_t len) {
    std::size_t received = 0;
    while (received < len) {
        auto n = recv(static_cast<int>(sock_),
                      reinterpret_cast<char*>(buf + received),
                      static_cast<int>(len - received), 0);
        if (n <= 0) return false;
        received += static_cast<std::size_t>(n);
    }
    return true;
}

bool TcpClient::SendFrame(const std::vector<uint8_t>& frame) {
    // Frame is already [len:4][payload...] from FrameMessage()
    return SendAll(frame.data(), frame.size());
}

bool TcpClient::RecvFrame(std::vector<uint8_t>& out) {
    // Read 4-byte length prefix
    uint8_t len_buf[4];
    if (!RecvAll(len_buf, 4)) return false;

    uint32_t payload_len = static_cast<uint32_t>(len_buf[0]) |
                           (static_cast<uint32_t>(len_buf[1]) << 8) |
                           (static_cast<uint32_t>(len_buf[2]) << 16) |
                           (static_cast<uint32_t>(len_buf[3]) << 24);

    if (payload_len == 0 || payload_len > 64 * 1024 * 1024) {
        MQ_LOG_ERROR("Invalid frame length: %u", payload_len);
        return false;
    }

    out.resize(payload_len);
    return RecvAll(out.data(), payload_len);
}

// ============================================================
//  TcpServer
// ============================================================

TcpServer::~TcpServer() {
    Stop();
}

bool TcpServer::Start(const std::string& host, int port, RequestHandler handler) {
    handler_ = std::move(handler);

    auto s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
#ifdef _WIN32
    if (s == INVALID_SOCKET) {
#else
    if (s < 0) {
#endif
        MQ_LOG_ERROR("socket() failed for server");
        return false;
    }

    // Allow reuse
    int opt = 1;
    setsockopt(static_cast<int>(s), SOL_SOCKET, SO_REUSEADDR,
               reinterpret_cast<const char*>(&opt), sizeof(opt));

    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_port = htons(static_cast<uint16_t>(port));
    inet_pton(AF_INET, host.c_str(), &addr.sin_addr);

    if (bind(static_cast<int>(s), reinterpret_cast<sockaddr*>(&addr),
             sizeof(addr)) != 0) {
        MQ_LOG_ERROR("bind() failed on %s:%d", host.c_str(), port);
        NetClose(static_cast<SocketHandle>(s));
        return false;
    }

    if (listen(static_cast<int>(s), 64) != 0) {
        MQ_LOG_ERROR("listen() failed");
        NetClose(static_cast<SocketHandle>(s));
        return false;
    }

    listen_sock_ = static_cast<SocketHandle>(s);
    running_ = true;

    accept_thread_ = std::thread(&TcpServer::AcceptLoop, this);

    MQ_LOG_INFO("TCP server listening on %s:%d", host.c_str(), port);
    return true;
}

namespace {
// Waking a thread that is blocked in recv()/accept() on a socket we want to
// drop differs per OS:
//   Linux:   shutdown(SHUT_RDWR) wakes it (recv returns 0). close() does NOT,
//            and closing an fd another thread still uses risks fd reuse.
//   Windows: shutdown() does not cancel a pending blocking recv; closesocket()
//            does (recv fails with WSAEINTR / WSAENOTSOCK).
void ShutdownBoth(SocketHandle s) {
#ifdef _WIN32
    ::shutdown(static_cast<SOCKET>(s), SD_BOTH);
#else
    ::shutdown(static_cast<int>(s), SHUT_RDWR);
#endif
}
}  // namespace

void TcpServer::Stop() {
    running_ = false;
    if (listen_sock_ != kInvalidSocket) {
        ShutdownBoth(listen_sock_);
        NetClose(listen_sock_);
        listen_sock_ = kInvalidSocket;
    }
    {
        std::lock_guard<std::mutex> lock(clients_mu_);
        for (auto s : client_socks_) ShutdownBoth(s);
#ifdef _WIN32
        // Close here and forget the handle so HandleClient does not close it
        // a second time (the number could already belong to a new socket).
        for (auto s : client_socks_) NetClose(s);
        client_socks_.clear();
#endif
    }
    if (accept_thread_.joinable()) {
        accept_thread_.join();
    }
    for (auto& t : client_threads_) {
        if (t.joinable()) t.join();
    }
    client_threads_.clear();
    MQ_LOG_INFO("TCP server stopped");
}

void TcpServer::AcceptLoop() {
    while (running_) {
        sockaddr_in client_addr{};
        int addr_len = sizeof(client_addr);

#ifdef _WIN32
        auto client = accept(static_cast<SOCKET>(listen_sock_),
                             reinterpret_cast<sockaddr*>(&client_addr),
                             &addr_len);
        if (client == INVALID_SOCKET) {
#else
        auto client = accept(static_cast<int>(listen_sock_),
                             reinterpret_cast<sockaddr*>(&client_addr),
                             reinterpret_cast<socklen_t*>(&addr_len));
        if (client < 0) {
#endif
            if (running_) {
                MQ_LOG_DEBUG("accept() returned (server stopping)");
            }
            break;
        }

        MQ_LOG_INFO("New client connection accepted");
        auto client_sock = static_cast<SocketHandle>(client);
        {
            std::lock_guard<std::mutex> lock(clients_mu_);
            client_socks_.push_back(client_sock);
        }
        client_threads_.emplace_back(&TcpServer::HandleClient, this, client_sock);
    }
}

void TcpServer::HandleClient(SocketHandle client_sock) {
    // Helper lambdas for this client
    auto recv_all = [&](uint8_t* buf, std::size_t len) -> bool {
        std::size_t received = 0;
        while (received < len) {
            auto n = recv(static_cast<int>(client_sock),
                          reinterpret_cast<char*>(buf + received),
                          static_cast<int>(len - received), 0);
            if (n <= 0) return false;
            received += static_cast<std::size_t>(n);
        }
        return true;
    };

    auto send_all = [&](const uint8_t* data, std::size_t len) -> bool {
        std::size_t sent = 0;
        while (sent < len) {
            auto n = send(static_cast<int>(client_sock),
                          reinterpret_cast<const char*>(data + sent),
                          static_cast<int>(len - sent), 0);
            if (n <= 0) return false;
            sent += static_cast<std::size_t>(n);
        }
        return true;
    };

    while (running_) {
        // Read frame: [len:4][payload...]
        uint8_t len_buf[4];
        if (!recv_all(len_buf, 4)) break;

        uint32_t payload_len = static_cast<uint32_t>(len_buf[0]) |
                               (static_cast<uint32_t>(len_buf[1]) << 8) |
                               (static_cast<uint32_t>(len_buf[2]) << 16) |
                               (static_cast<uint32_t>(len_buf[3]) << 24);

        if (payload_len == 0 || payload_len > 64 * 1024 * 1024) break;

        std::vector<uint8_t> payload(payload_len);
        if (!recv_all(payload.data(), payload_len)) break;

        // Dispatch to handler
        auto response = handler_(payload.data(), payload.size());

        // Send response (already framed by handler)
        if (!response.empty()) {
            if (!send_all(response.data(), response.size())) break;
        }
    }

    bool still_ours = false;
    {
        std::lock_guard<std::mutex> lock(clients_mu_);
        auto it = std::find(client_socks_.begin(), client_socks_.end(), client_sock);
        if (it != client_socks_.end()) {
            client_socks_.erase(it);
            still_ours = true;
        }
    }
    if (still_ours) NetClose(client_sock);  // else Stop() already closed it
    MQ_LOG_DEBUG("Client disconnected");
}

}  // namespace mq
