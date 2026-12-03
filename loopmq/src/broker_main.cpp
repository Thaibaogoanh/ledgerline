// loopmq-broker: the broker as a standalone server process.
//
//   loopmq-broker --data ./mq-data --port 9092 [--host 127.0.0.1]
//                 [--fsync every|flush|never] [--group-commit on|off]
//
// Prints one line "loopmq-broker listening on HOST:PORT" to stdout once the
// socket is bound, so scripts and tests can wait for readiness, then runs
// until SIGINT/SIGTERM (Ctrl+C).
//
// Shutdown is deliberately abrupt: every acknowledged Produce was already
// fsynced (policy "every") and every CommitOffset was fsynced + renamed before
// its OK left the socket, so there is nothing left in memory that must be
// written. That is the same property that makes kill -9 safe.

#include <atomic>
#include <chrono>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>

#include "broker/broker.hpp"
#include "common/config.hpp"
#include "common/logger.hpp"

namespace {

std::atomic<bool> g_stop{false};

void OnSignal(int) { g_stop.store(true); }

[[noreturn]] void Usage(const char* why) {
    std::fprintf(stderr,
                 "error: %s\n"
                 "usage: loopmq-broker --data DIR [--host H] [--port P] "
                 "[--fsync every|flush|never] [--group-commit on|off] [--verbose]\n",
                 why);
    std::exit(2);
}

}  // namespace

int main(int argc, char* argv[]) {
    mq::BrokerConfig cfg;
    cfg.data_dir = "mq-data";
    mq::LogLevel level = mq::LogLevel::Warn;

    for (int i = 1; i < argc; ++i) {
        std::string a = argv[i];
        auto next = [&]() -> std::string {
            if (i + 1 >= argc) Usage(("missing value for " + a).c_str());
            return argv[++i];
        };
        if (a == "--data") {
            cfg.data_dir = next();
        } else if (a == "--host") {
            cfg.host = next();
        } else if (a == "--port") {
            cfg.port = std::atoi(next().c_str());
            if (cfg.port <= 0 || cfg.port > 65535) Usage("bad --port");
        } else if (a == "--fsync") {
            std::string p = next();
            if (p == "every") {
                cfg.fsync_policy = mq::FsyncPolicy::EveryAppend;
            } else if (p == "flush") {
                cfg.fsync_policy = mq::FsyncPolicy::OnFlush;
            } else if (p == "never") {
                cfg.fsync_policy = mq::FsyncPolicy::Never;
            } else {
                Usage("bad --fsync");
            }
        } else if (a == "--group-commit") {
            std::string v = next();
            if (v != "on" && v != "off") Usage("bad --group-commit");
            cfg.group_commit = v == "on";
        } else if (a == "--verbose") {
            level = mq::LogLevel::Info;
        } else {
            Usage(("unknown flag " + a).c_str());
        }
    }

    mq::Logger::Instance().SetLevel(level);
    std::signal(SIGINT, OnSignal);
    std::signal(SIGTERM, OnSignal);

    mq::Broker broker(cfg);
    if (!broker.Start()) {
        std::fprintf(stderr, "cannot listen on %s:%d\n", cfg.host.c_str(), cfg.port);
        return 1;
    }
    std::printf("loopmq-broker listening on %s:%d (io: %s)\n", cfg.host.c_str(), broker.Port(),
                mq::TcpServer::Backend());
    std::fflush(stdout);

    while (!g_stop.load()) {
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
    }
    std::printf("loopmq-broker stopping\n");
    std::fflush(stdout);
    broker.Stop();
    return 0;
}
