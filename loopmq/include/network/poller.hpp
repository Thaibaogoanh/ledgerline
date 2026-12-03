#pragma once

#include <cstdint>
#include <memory>
#include <vector>

#include "network/tcp.hpp"

namespace mq {

/// One readiness notification from the kernel.
struct PollEvent {
    SocketHandle sock = kInvalidSocket;
    bool readable = false;  // data (or EOF, or a pending accept) is waiting
    bool writable = false;  // the send buffer has room again
    bool error = false;     // error / hang-up: read to find out, then close
};

/// "Tell me which of these sockets are ready" — the core of an event loop.
///
/// Backends (chosen at compile time):
///   Linux:   epoll. The kernel keeps the interest list; epoll_wait returns
///            only ready sockets, so a wait costs O(ready), not O(watched).
///   Windows: WSAPoll. Same model as poll(2): the whole interest array is
///            passed on every call, cost O(watched). Fine for tens of
///            connections; IOCP would be the scalable Windows API, but it is
///            completion-based (see docs/os/03), a different program shape.
///   other:   poll(2).
///
/// All backends are LEVEL-triggered: a socket is reported on every Wait()
/// while it stays ready. Simpler to get right than edge-triggered epoll
/// (EPOLLET), which reports a change only once and therefore requires
/// draining every socket until EAGAIN or losing wake-ups forever.
/// The server switches interest on and off instead (muting), see TcpServer.
class Poller {
  public:
    static constexpr uint32_t kRead = 1;
    static constexpr uint32_t kWrite = 2;

    Poller();
    ~Poller();
    Poller(const Poller&) = delete;
    Poller& operator=(const Poller&) = delete;

    /// False if the backend could not be created (e.g. epoll_create1 failed).
    bool Ok() const;

    bool Add(SocketHandle s, uint32_t interest);
    bool Modify(SocketHandle s, uint32_t interest);
    void Remove(SocketHandle s);

    /// Wait up to timeout_ms (-1 = forever) and fill `out` with ready
    /// sockets. Returns the number of events (0 on timeout or EINTR).
    int Wait(std::vector<PollEvent>& out, int timeout_ms);

    /// "epoll", "WSAPoll" or "poll".
    static const char* Backend();

  private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

}  // namespace mq
