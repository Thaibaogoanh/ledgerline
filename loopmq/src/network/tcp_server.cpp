// Event-loop TCP server. See the long comment on TcpServer in tcp.hpp and
// docs/loopmq/02-event-loop-group-commit.md for the design.

#include <algorithm>
#include <chrono>
#include <cstring>

#include "common/logger.hpp"
#include "network/poller.hpp"
#include "network/tcp.hpp"

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/eventfd.h>
#endif
#endif

namespace mq {

namespace {

using Clock = std::chrono::steady_clock;

constexpr std::size_t kMaxFrame = 64u * 1024 * 1024;
constexpr std::size_t kReadChunk = 64 * 1024;

#ifdef _WIN32
// Linux sends SIGPIPE (default action: kill the process) when you write to a
// connection the peer already closed; MSG_NOSIGNAL turns that into EPIPE.
// Windows has no signals, send() just fails.
constexpr int kSendFlags = 0;
#elif defined(MSG_NOSIGNAL)
constexpr int kSendFlags = MSG_NOSIGNAL;
#else
constexpr int kSendFlags = 0;  // macOS: SO_NOSIGPIPE would be needed
#endif

bool WouldBlock() {
#ifdef _WIN32
    int e = ::WSAGetLastError();
    return e == WSAEWOULDBLOCK;
#else
    return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR;
#endif
}

bool SetNonBlocking(SocketHandle s) {
#ifdef _WIN32
    u_long on = 1;
    return ::ioctlsocket(static_cast<SOCKET>(s), FIONBIO, &on) == 0;
#else
    int flags = ::fcntl(s, F_GETFL, 0);
    return flags >= 0 && ::fcntl(s, F_SETFL, flags | O_NONBLOCK) == 0;
#endif
}

void SetNoDelay(SocketHandle s) {
    int on = 1;
    ::setsockopt(static_cast<decltype(::socket(0, 0, 0))>(s), IPPROTO_TCP, TCP_NODELAY,
                 reinterpret_cast<const char*>(&on), sizeof(on));
}

long RawRecv(SocketHandle s, uint8_t* buf, std::size_t len) {
#ifdef _WIN32
    return ::recv(static_cast<SOCKET>(s), reinterpret_cast<char*>(buf),
                  static_cast<int>(len), 0);
#else
    return static_cast<long>(::recv(s, buf, len, 0));
#endif
}

long RawSend(SocketHandle s, const uint8_t* buf, std::size_t len) {
#ifdef _WIN32
    return ::send(static_cast<SOCKET>(s), reinterpret_cast<const char*>(buf),
                  static_cast<int>(len), kSendFlags);
#else
    return static_cast<long>(::send(s, buf, len, kSendFlags));
#endif
}

uint32_t GetU32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

#if defined(_WIN32)
// No pipes or eventfd for WSAPoll (it accepts sockets only), so the wake-up
// channel is a TCP connection to ourselves over loopback.
bool MakeWakePair(SocketHandle& rd, SocketHandle& wr) {
    SOCKET l = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (l == INVALID_SOCKET) return false;
    sockaddr_in a{};
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    a.sin_port = 0;
    int alen = sizeof(a);
    bool ok = ::bind(l, reinterpret_cast<sockaddr*>(&a), sizeof(a)) == 0 &&
              ::listen(l, 1) == 0 &&
              ::getsockname(l, reinterpret_cast<sockaddr*>(&a), &alen) == 0;
    SOCKET w = ok ? ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP) : INVALID_SOCKET;
    ok = ok && w != INVALID_SOCKET &&
         ::connect(w, reinterpret_cast<sockaddr*>(&a), sizeof(a)) == 0;
    SOCKET r = ok ? ::accept(l, nullptr, nullptr) : INVALID_SOCKET;
    ::closesocket(l);
    if (!ok || r == INVALID_SOCKET) {
        if (w != INVALID_SOCKET) ::closesocket(w);
        return false;
    }
    rd = static_cast<SocketHandle>(r);
    wr = static_cast<SocketHandle>(w);
    SetNonBlocking(rd);
    SetNonBlocking(wr);
    SetNoDelay(wr);
    return true;
}
#elif defined(__linux__)
// eventfd: a kernel 64-bit counter with a file descriptor. write() adds,
// read() returns and resets it, and epoll reports it readable while > 0.
// One fd, no buffer to fill up, cheaper than a pipe.
bool MakeWakePair(SocketHandle& rd, SocketHandle& wr) {
    int fd = ::eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    if (fd < 0) return false;
    rd = wr = fd;
    return true;
}
#else
bool MakeWakePair(SocketHandle& rd, SocketHandle& wr) {
    int sv[2];
    if (::socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) return false;
    rd = sv[0];
    wr = sv[1];
    SetNonBlocking(rd);
    SetNonBlocking(wr);
    return true;
}
#endif

}  // namespace

struct TcpServer::Conn {
    ConnId id = 0;
    SocketHandle sock = kInvalidSocket;
    std::vector<uint8_t> in;   // bytes received, not yet consumed
    std::size_t in_off = 0;    // consumed prefix of `in`
    std::vector<uint8_t> out;  // bytes to send
    std::size_t out_off = 0;   // already sent prefix of `out`
    bool busy = false;         // a request is in flight (connection muted)
    bool dispatching = false;  // inside Dispatch(): Respond must not recurse
    bool closing = false;
    uint32_t interest = 0;
};

struct TcpServer::Timer {
    Clock::time_point due;
    TimerId id;
    // min-heap on `due` (std::push_heap builds a max-heap, so invert)
    bool operator<(const Timer& o) const { return due > o.due; }
};

TcpServer::TcpServer() = default;

TcpServer::~TcpServer() { Stop(); }

const char* TcpServer::Backend() { return Poller::Backend(); }

bool TcpServer::Start(const std::string& host, int port, FrameHandler handler) {
    if (running_) return false;
    handler_ = std::move(handler);
    poller_ = std::make_unique<Poller>();
    if (!poller_->Ok()) return false;

    auto s = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
#ifdef _WIN32
    if (s == INVALID_SOCKET) return false;
    // On Windows SO_REUSEADDR would let ANOTHER process bind the same port
    // while we listen on it. SO_EXCLUSIVEADDRUSE forbids that; TIME_WAIT is
    // not a problem for a listening socket on Windows anyway.
    int opt = 1;
    ::setsockopt(s, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
                 reinterpret_cast<const char*>(&opt), sizeof(opt));
#else
    if (s < 0) return false;
    // Linux: restart on the same port while old connections sit in TIME_WAIT.
    int opt = 1;
    ::setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt));
#endif
    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_port = htons(static_cast<uint16_t>(port));
    ::inet_pton(AF_INET, host.c_str(), &addr.sin_addr);
    if (::bind(s, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0 ||
        ::listen(s, 128) != 0) {
        MQ_LOG_ERROR("bind/listen on %s:%d failed", host.c_str(), port);
        NetClose(static_cast<SocketHandle>(s));
        return false;
    }
#ifdef _WIN32
    int alen = sizeof(addr);
#else
    socklen_t alen = sizeof(addr);
#endif
    ::getsockname(s, reinterpret_cast<sockaddr*>(&addr), &alen);
    bound_port_ = ntohs(addr.sin_port);
    listen_sock_ = static_cast<SocketHandle>(s);
    SetNonBlocking(listen_sock_);

    if (!MakeWakePair(wake_read_, wake_write_)) {
        MQ_LOG_ERROR("cannot create wake-up channel");
        NetClose(listen_sock_);
        listen_sock_ = kInvalidSocket;
        return false;
    }
    poller_->Add(listen_sock_, Poller::kRead);
    poller_->Add(wake_read_, Poller::kRead);

    running_ = true;
    loop_thread_ = std::thread(&TcpServer::Loop, this);
    MQ_LOG_INFO("TCP server (%s) listening on %s:%d", Backend(), host.c_str(), bound_port_);
    return true;
}

void TcpServer::Stop() {
    if (!loop_thread_.joinable()) return;
    {
        // Under post_mu_: after this, no Post() can enqueue or touch the
        // wake-up fd (Post checks running_ and wakes while holding the lock).
        std::lock_guard<std::mutex> lock(post_mu_);
        running_ = false;
        Wake();
    }
    loop_thread_.join();
    // The loop closed every connection and the listen socket on its way out.
    std::lock_guard<std::mutex> lock(post_mu_);
#ifdef __linux__
    NetClose(wake_read_);  // eventfd: one fd for both ends
#else
    NetClose(wake_read_);
    NetClose(wake_write_);
#endif
    wake_read_ = wake_write_ = kInvalidSocket;
    posted_.clear();
    MQ_LOG_INFO("TCP server stopped");
}

TcpServer::Stats TcpServer::GetStats() const {
    Stats s;
    s.accepted = stat_accepted_.load();
    s.requests = stat_requests_.load();
    s.loop_iterations = stat_iterations_.load();
    s.wakeups = stat_wakeups_.load();
    return s;
}

// ------------------------------------------------------------------ loop

void TcpServer::Loop() {
    std::vector<PollEvent> events;
    while (running_) {
        poller_->Wait(events, NextTimeoutMs());
        stat_iterations_.fetch_add(1, std::memory_order_relaxed);
        for (const auto& ev : events) {
            if (ev.sock == listen_sock_) {
                AcceptAll();
            } else if (ev.sock == wake_read_) {
                DrainWake();
            } else {
                auto it = by_sock_.find(ev.sock);
                if (it == by_sock_.end()) continue;  // closed earlier in this batch
                auto c = conns_.find(it->second);
                if (c != conns_.end()) {
                    OnConnEvent(*c->second, ev.readable, ev.writable, ev.error);
                }
            }
        }
        RunPosted();
        RunTimers();
        ReapClosed();
    }
    CloseAll();
}

void TcpServer::AcceptAll() {
    // Level-triggered, but draining the accept queue in one go saves a
    // Wait() per connection when many arrive at once.
    for (;;) {
#ifdef _WIN32
        SOCKET a = ::accept(static_cast<SOCKET>(listen_sock_), nullptr, nullptr);
        if (a == INVALID_SOCKET) return;
#else
        int a = ::accept4(listen_sock_, nullptr, nullptr, SOCK_CLOEXEC);
        if (a < 0) return;  // EAGAIN (queue empty) or a transient error
#endif
        auto sock = static_cast<SocketHandle>(a);
        SetNonBlocking(sock);
        SetNoDelay(sock);
        auto c = std::make_unique<Conn>();
        c->id = ++next_conn_id_;
        c->sock = sock;
        c->interest = Poller::kRead;
        if (!poller_->Add(sock, c->interest)) {
            NetClose(sock);
            continue;
        }
        by_sock_[sock] = c->id;
        conns_[c->id] = std::move(c);
        stat_accepted_.fetch_add(1, std::memory_order_relaxed);
    }
}

void TcpServer::OnConnEvent(Conn& c, bool readable, bool writable, bool error) {
    if (c.closing) return;
    if (readable || error) ReadAvailable(c);  // an error shows up as recv() <= 0
    if (c.closing) return;
    if (writable) FlushOut(c);
    if (c.closing) return;
    Dispatch(c);
    UpdateInterest(c);
}

void TcpServer::ReadAvailable(Conn& c) {
    // Compact the consumed prefix before it grows without bound.
    if (c.in_off > 0 && c.in_off * 2 >= c.in.size()) {
        c.in.erase(c.in.begin(), c.in.begin() + static_cast<std::ptrdiff_t>(c.in_off));
        c.in_off = 0;
    }
    for (;;) {
        std::size_t old = c.in.size();
        c.in.resize(old + kReadChunk);
        long n = RawRecv(c.sock, c.in.data() + old, kReadChunk);
        if (n > 0) {
            c.in.resize(old + static_cast<std::size_t>(n));
            if (static_cast<std::size_t>(n) < kReadChunk) return;  // buffer drained
            continue;
        }
        c.in.resize(old);
        if (n < 0 && WouldBlock()) return;
        MarkClosing(c);  // n == 0: peer closed (FIN); n < 0: reset etc.
        return;
    }
}

void TcpServer::Dispatch(Conn& c) {
    c.dispatching = true;
    // A loop, not recursion: a handler that answers inline (Respond inside
    // handler_) clears `busy`, and the next pipelined frame is taken here.
    while (!c.busy && !c.closing) {
        std::size_t avail = c.in.size() - c.in_off;
        if (avail < 4) break;
        const uint8_t* p = c.in.data() + c.in_off;
        uint32_t len = GetU32(p);
        if (len == 0 || len > kMaxFrame) {
            MQ_LOG_WARN("conn %llu: bad frame length %u, closing",
                        static_cast<unsigned long long>(c.id), len);
            MarkClosing(c);
            break;
        }
        if (avail < 4 + static_cast<std::size_t>(len)) break;
        std::vector<uint8_t> payload(p + 4, p + 4 + len);
        c.in_off += 4 + static_cast<std::size_t>(len);
        c.busy = true;
        stat_requests_.fetch_add(1, std::memory_order_relaxed);
        try {
            handler_(c.id, std::move(payload));
        } catch (const std::exception& e) {
            MQ_LOG_ERROR("handler threw: %s; closing connection", e.what());
            MarkClosing(c);
        }
    }
    c.dispatching = false;
}

void TcpServer::Respond(ConnId id, std::vector<uint8_t> framed) {
    auto it = conns_.find(id);
    if (it == conns_.end()) return;  // connection gone: drop the answer
    Conn& c = *it->second;
    if (c.closing) return;
    if (c.out_off == c.out.size()) {
        c.out = std::move(framed);
        c.out_off = 0;
    } else {
        c.out.insert(c.out.end(), framed.begin(), framed.end());
    }
    c.busy = false;
    FlushOut(c);  // usually the whole response fits in the send buffer now
    if (!c.dispatching) Dispatch(c);  // next pipelined request, if any
    UpdateInterest(c);
}

void TcpServer::FlushOut(Conn& c) {
    while (!c.closing && c.out_off < c.out.size()) {
        long n = RawSend(c.sock, c.out.data() + c.out_off, c.out.size() - c.out_off);
        if (n > 0) {
            c.out_off += static_cast<std::size_t>(n);
            continue;
        }
        if (n < 0 && WouldBlock()) return;  // send buffer full: wait for EPOLLOUT
        MarkClosing(c);
        return;
    }
    if (c.out_off == c.out.size()) {
        c.out.clear();
        c.out_off = 0;
    }
}

void TcpServer::UpdateInterest(Conn& c) {
    if (c.closing) return;
    uint32_t want = 0;
    if (!c.busy) want |= Poller::kRead;                  // muted while busy
    if (c.out_off < c.out.size()) want |= Poller::kWrite;  // only when blocked
    if (want != c.interest) {
        poller_->Modify(c.sock, want);
        c.interest = want;
    }
}

void TcpServer::MarkClosing(Conn& c) {
    if (c.closing) return;
    c.closing = true;
    closing_.push_back(c.id);
}

void TcpServer::ReapClosed() {
    // Closing is deferred to the end of an iteration so no code above ever
    // holds a reference to a Conn that was freed underneath it.
    for (ConnId id : closing_) {
        auto it = conns_.find(id);
        if (it == conns_.end()) continue;
        poller_->Remove(it->second->sock);  // before close(): see Poller::Remove
        by_sock_.erase(it->second->sock);
        NetClose(it->second->sock);
        conns_.erase(it);
    }
    closing_.clear();
}

void TcpServer::CloseAll() {
    for (auto& [id, c] : conns_) {
        poller_->Remove(c->sock);
        NetClose(c->sock);
    }
    conns_.clear();
    by_sock_.clear();
    closing_.clear();
    timer_heap_.clear();
    timer_fns_.clear();
    if (listen_sock_ != kInvalidSocket) {
        poller_->Remove(listen_sock_);
        NetClose(listen_sock_);
        listen_sock_ = kInvalidSocket;
    }
    poller_->Remove(wake_read_);
}

// ------------------------------------------------------- cross-thread work

void TcpServer::Post(std::function<void()> fn) {
    std::lock_guard<std::mutex> lock(post_mu_);
    if (!running_) return;  // stopped: the task would never run
    posted_.push_back(std::move(fn));
    // Only the first Post since the loop last drained pays for a syscall.
    // Waking while holding the lock keeps Stop() from closing the fd under us.
    if (!wake_pending_.exchange(true)) Wake();
}

void TcpServer::Wake() {
    stat_wakeups_.fetch_add(1, std::memory_order_relaxed);
#ifdef __linux__
    uint64_t one = 1;
    [[maybe_unused]] auto r = ::write(wake_write_, &one, sizeof(one));
#else
    uint8_t b = 1;
    RawSend(wake_write_, &b, 1);
#endif
}

void TcpServer::DrainWake() {
#ifdef __linux__
    uint64_t v;
    [[maybe_unused]] auto r = ::read(wake_read_, &v, sizeof(v));
#else
    uint8_t buf[256];
    while (RawRecv(wake_read_, buf, sizeof(buf)) > 0) {
    }
#endif
}

void TcpServer::RunPosted() {
    std::vector<std::function<void()>> batch;
    {
        std::lock_guard<std::mutex> lock(post_mu_);
        batch.swap(posted_);
        // Reset under the lock: a Post after this point sees false and wakes.
        wake_pending_.store(false);
    }
    for (auto& fn : batch) fn();
}

// ------------------------------------------------------------------ timers

TimerId TcpServer::AddTimer(int delay_ms, std::function<void()> fn) {
    TimerId id = ++next_timer_id_;
    timer_fns_[id] = std::move(fn);
    timer_heap_.push_back({Clock::now() + std::chrono::milliseconds(delay_ms), id});
    std::push_heap(timer_heap_.begin(), timer_heap_.end());
    return id;
}

void TcpServer::CancelTimer(TimerId id) {
    // Lazy: the heap entry stays and is skipped when it comes due.
    timer_fns_.erase(id);
}

int TcpServer::NextTimeoutMs() const {
    if (timer_heap_.empty()) return -1;  // nothing scheduled: sleep until I/O
    auto now = Clock::now();
    auto due = timer_heap_.front().due;
    if (due <= now) return 0;
    // Round UP: waking 0.4 ms early would spin through a zero-timeout Wait.
    auto us = std::chrono::duration_cast<std::chrono::microseconds>(due - now).count();
    return static_cast<int>((us + 999) / 1000);
}

void TcpServer::RunTimers() {
    auto now = Clock::now();
    while (!timer_heap_.empty() && timer_heap_.front().due <= now) {
        std::pop_heap(timer_heap_.begin(), timer_heap_.end());
        TimerId id = timer_heap_.back().id;
        timer_heap_.pop_back();
        auto it = timer_fns_.find(id);
        if (it == timer_fns_.end()) continue;  // cancelled
        auto fn = std::move(it->second);
        timer_fns_.erase(it);
        fn();
    }
}

}  // namespace mq
