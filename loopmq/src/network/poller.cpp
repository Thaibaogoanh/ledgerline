#include "network/poller.hpp"

#include <cerrno>
#include <unordered_map>

#include "common/logger.hpp"

#if defined(__linux__)
#include <sys/epoll.h>
#include <unistd.h>
#define MQ_POLLER_EPOLL 1
#elif defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#else
#include <poll.h>
#endif

namespace mq {

#ifdef MQ_POLLER_EPOLL
// ======================================================================
//  epoll
// ======================================================================
//  epoll_create1 -> a kernel object holding the interest list (a red-black
//  tree keyed by fd) and a ready list. When a socket gets data, the TCP stack
//  calls the epoll callback registered on the socket's wait queue, which
//  links the entry into the ready list. epoll_wait just copies the ready list
//  out: no scan of all watched sockets, unlike select/poll.

struct Poller::Impl {
    int epfd = -1;
    std::vector<epoll_event> buf = std::vector<epoll_event>(256);
};

namespace {
uint32_t ToEpoll(uint32_t interest) {
    uint32_t ev = 0;
    if (interest & Poller::kRead) ev |= EPOLLIN;
    if (interest & Poller::kWrite) ev |= EPOLLOUT;
    // EPOLLERR and EPOLLHUP are always reported, no need to ask.
    return ev;
}
}  // namespace

Poller::Poller() : impl_(std::make_unique<Impl>()) {
    impl_->epfd = ::epoll_create1(EPOLL_CLOEXEC);
    if (impl_->epfd < 0) MQ_LOG_ERROR("epoll_create1 failed: errno %d", errno);
}

Poller::~Poller() {
    if (impl_->epfd >= 0) ::close(impl_->epfd);
}

bool Poller::Ok() const { return impl_->epfd >= 0; }

bool Poller::Add(SocketHandle s, uint32_t interest) {
    epoll_event ev{};
    ev.events = ToEpoll(interest);
    ev.data.fd = s;
    return ::epoll_ctl(impl_->epfd, EPOLL_CTL_ADD, s, &ev) == 0;
}

bool Poller::Modify(SocketHandle s, uint32_t interest) {
    epoll_event ev{};
    ev.events = ToEpoll(interest);
    ev.data.fd = s;
    return ::epoll_ctl(impl_->epfd, EPOLL_CTL_MOD, s, &ev) == 0;
}

void Poller::Remove(SocketHandle s) {
    // Must happen BEFORE close(s): epoll tracks the open file description,
    // not the number, so a closed-but-dup'ed fd would stay registered.
    ::epoll_ctl(impl_->epfd, EPOLL_CTL_DEL, s, nullptr);
}

int Poller::Wait(std::vector<PollEvent>& out, int timeout_ms) {
    out.clear();
    int n = ::epoll_wait(impl_->epfd, impl_->buf.data(),
                         static_cast<int>(impl_->buf.size()), timeout_ms);
    if (n < 0) {
        if (errno != EINTR) MQ_LOG_ERROR("epoll_wait failed: errno %d", errno);
        return 0;
    }
    for (int i = 0; i < n; ++i) {
        const auto& e = impl_->buf[static_cast<std::size_t>(i)];
        PollEvent pe;
        pe.sock = e.data.fd;
        pe.readable = (e.events & (EPOLLIN | EPOLLRDHUP)) != 0;
        pe.writable = (e.events & EPOLLOUT) != 0;
        pe.error = (e.events & (EPOLLERR | EPOLLHUP)) != 0;
        out.push_back(pe);
    }
    return n;
}

const char* Poller::Backend() { return "epoll"; }

#else
// ======================================================================
//  poll(2) / WSAPoll: the interest set lives in user space and is handed to
//  the kernel on every call. Removal swaps the last entry into the hole so
//  the array stays dense (O(1) instead of shifting).
// ======================================================================

#ifdef _WIN32
using PollFd = WSAPOLLFD;
#else
using PollFd = pollfd;
#endif

struct Poller::Impl {
    std::vector<PollFd> fds;
    std::unordered_map<SocketHandle, std::size_t> index;
};

namespace {
short ToPoll(uint32_t interest) {
    short ev = 0;
    if (interest & Poller::kRead) ev |= POLLIN;    // WSAPoll: POLLRDNORM|POLLRDBAND
    if (interest & Poller::kWrite) ev |= POLLOUT;  // WSAPoll: POLLWRNORM
    return ev;
}
}  // namespace

Poller::Poller() : impl_(std::make_unique<Impl>()) {}
Poller::~Poller() = default;

bool Poller::Ok() const { return true; }

bool Poller::Add(SocketHandle s, uint32_t interest) {
    if (impl_->index.count(s)) return false;
    PollFd p{};
#ifdef _WIN32
    p.fd = static_cast<SOCKET>(s);
#else
    p.fd = s;
#endif
    p.events = ToPoll(interest);
    impl_->index[s] = impl_->fds.size();
    impl_->fds.push_back(p);
    return true;
}

bool Poller::Modify(SocketHandle s, uint32_t interest) {
    auto it = impl_->index.find(s);
    if (it == impl_->index.end()) return false;
    impl_->fds[it->second].events = ToPoll(interest);
    return true;
}

void Poller::Remove(SocketHandle s) {
    auto it = impl_->index.find(s);
    if (it == impl_->index.end()) return;
    std::size_t hole = it->second;
    std::size_t last = impl_->fds.size() - 1;
    if (hole != last) {
        impl_->fds[hole] = impl_->fds[last];
        impl_->index[static_cast<SocketHandle>(impl_->fds[hole].fd)] = hole;
    }
    impl_->fds.pop_back();
    impl_->index.erase(it);
}

int Poller::Wait(std::vector<PollEvent>& out, int timeout_ms) {
    out.clear();
    if (impl_->fds.empty()) return 0;
#ifdef _WIN32
    int n = ::WSAPoll(impl_->fds.data(), static_cast<ULONG>(impl_->fds.size()), timeout_ms);
#else
    int n = ::poll(impl_->fds.data(), static_cast<nfds_t>(impl_->fds.size()), timeout_ms);
#endif
    if (n <= 0) return 0;  // timeout, EINTR or error: the loop just goes round
    for (const auto& p : impl_->fds) {
        if (p.revents == 0) continue;
        PollEvent pe;
        pe.sock = static_cast<SocketHandle>(p.fd);
        pe.readable = (p.revents & POLLIN) != 0;
        pe.writable = (p.revents & POLLOUT) != 0;
        pe.error = (p.revents & (POLLERR | POLLHUP | POLLNVAL)) != 0;
        out.push_back(pe);
    }
    return static_cast<int>(out.size());
}

#ifdef _WIN32
const char* Poller::Backend() { return "WSAPoll"; }
#else
const char* Poller::Backend() { return "poll"; }
#endif

#endif

}  // namespace mq
