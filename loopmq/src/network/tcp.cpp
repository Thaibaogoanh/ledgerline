#include "network/tcp.hpp"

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
#if defined(_WIN32) || !defined(MSG_NOSIGNAL)
        constexpr int kFlags = 0;
#else
        constexpr int kFlags = MSG_NOSIGNAL;  // EPIPE instead of a fatal SIGPIPE
#endif
        auto n = send(static_cast<int>(sock_),
                      reinterpret_cast<const char*>(data + sent),
                      static_cast<int>(len - sent), kFlags);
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

}  // namespace mq
