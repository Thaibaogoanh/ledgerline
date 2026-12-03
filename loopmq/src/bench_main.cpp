// loopmq-bench: load generator for a running loopmq-broker.
//
//   loopmq-bench produce --port P [--conns 16] [--requests 500] [--size 200]
//       N connections, each sends `requests` Produce requests of one record
//       back-to-back (waits for each ACK). Reports ACKed records/s and ACK
//       latency percentiles. With fsync "every" an ACK means "on disk", so
//       this measures durable throughput: what group commit is about.
//
//   loopmq-bench e2e --port P [--count 500] [--interval-us 2000] [--poll long|short]
//       One producer publishes `count` records, one every interval; one
//       consumer reads them. Reports publish->delivery latency and how many
//       Fetch requests the consumer needed per record.
//         long:  Fetch v2, max_wait 1000 ms (phase 4 long-poll)
//         short: Fetch v1 + sleep 1 ms doubling to 50 ms when empty
//                (what the phase-3 Java client did)
//
//   loopmq-bench fetch --port P [--requests 500]
//       Writes one record, then reads it back `requests` times with Fetch v1:
//       the read path alone (request parse, segment read, response).
//
// Latency uses steady_clock inside this one process (the record carries the
// send time), so producer and consumer clocks are the same clock.

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

#include "common/logger.hpp"
#include "network/protocol.hpp"
#include "network/tcp.hpp"

namespace {

using Clock = std::chrono::steady_clock;

struct Args {
    std::string mode;
    std::string host = "127.0.0.1";
    int port = 9092;
    int conns = 16;
    int requests = 500;
    int size = 200;
    int count = 500;
    int interval_us = 2000;
    std::string poll = "long";
    std::string topic;
};

[[noreturn]] void Usage() {
    std::fprintf(stderr,
                 "usage: loopmq-bench produce|e2e|fetch --port P [--host H] [--conns N] "
                 "[--requests M] [--size B] [--count C] [--interval-us U] "
                 "[--poll long|short] [--topic T]\n");
    std::exit(2);
}

double Pct(std::vector<double>& v, double p) {
    if (v.empty()) return 0;
    std::size_t i = static_cast<std::size_t>(p / 100.0 * static_cast<double>(v.size() - 1));
    std::nth_element(v.begin(), v.begin() + static_cast<std::ptrdiff_t>(i), v.end());
    return v[i];
}

bool Call(mq::TcpClient& c, const std::vector<uint8_t>& frame, std::vector<uint8_t>& out) {
    return c.SendFrame(frame) && c.RecvFrame(out);
}

int RunProduce(const Args& a) {
    std::vector<std::vector<double>> lat(static_cast<std::size_t>(a.conns));
    std::atomic<int> errors{0};
    std::vector<std::thread> threads;
    const std::string value(static_cast<std::size_t>(a.size), 'x');
    auto t0 = Clock::now();
    for (int t = 0; t < a.conns; ++t) {
        threads.emplace_back([&, t] {
            mq::TcpClient c;
            if (!c.Connect(a.host, a.port)) {
                errors++;
                return;
            }
            auto& my = lat[static_cast<std::size_t>(t)];
            my.reserve(static_cast<std::size_t>(a.requests));
            for (int r = 0; r < a.requests; ++r) {
                mq::ProduceRequest req;
                req.header.api_key = mq::ApiKey::Produce;
                req.header.correlation_id = r;
                req.topic = a.topic;
                mq::Message m;
                m.key = {'k'};
                m.value.assign(value.begin(), value.end());
                req.messages.push_back(std::move(m));
                auto s = Clock::now();
                std::vector<uint8_t> raw;
                mq::ProduceResponse resp;
                if (!Call(c, mq::SerializeProduceRequest(req), raw) ||
                    !mq::DeserializeProduceResponse(raw.data(), raw.size(), resp) ||
                    resp.header.error != mq::ErrorCode::Ok) {
                    errors++;
                    return;
                }
                my.push_back(std::chrono::duration<double, std::micro>(Clock::now() - s).count());
            }
        });
    }
    for (auto& th : threads) th.join();
    double secs = std::chrono::duration<double>(Clock::now() - t0).count();
    std::vector<double> all;
    for (auto& v : lat) all.insert(all.end(), v.begin(), v.end());
    std::printf("produce conns=%d records=%zu size=%dB errors=%d: %.0f records/s, "
                "ack latency p50=%.0fus p99=%.0fus max=%.0fus (%.2fs)\n",
                a.conns, all.size(), a.size, errors.load(),
                static_cast<double>(all.size()) / secs, Pct(all, 50), Pct(all, 99),
                all.empty() ? 0 : *std::max_element(all.begin(), all.end()), secs);
    return errors.load() == 0 ? 0 : 1;
}

long long NowNs() {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(
               Clock::now().time_since_epoch())
        .count();
}

int RunFetch(const Args& a) {
    mq::TcpClient c;
    if (!c.Connect(a.host, a.port)) return 1;
    mq::ProduceRequest req;
    req.header.api_key = mq::ApiKey::Produce;
    req.topic = a.topic;
    mq::Message m;
    m.value = {'v'};
    req.messages.push_back(m);
    std::vector<uint8_t> raw;
    if (!Call(c, mq::SerializeProduceRequest(req), raw)) return 1;
    std::vector<double> lat;
    for (int i = 0; i < a.requests; ++i) {
        mq::FetchRequest f;
        f.header.api_key = mq::ApiKey::Fetch;
        f.header.correlation_id = i;
        f.topic = a.topic;
        f.max_records = 1;
        auto s0 = Clock::now();
        mq::FetchResponse fr;
        if (!Call(c, mq::SerializeFetchRequest(f), raw) ||
            !mq::DeserializeFetchResponse(raw.data(), raw.size(), fr) || fr.messages.size() != 1) {
            return 1;
        }
        lat.push_back(std::chrono::duration<double, std::micro>(Clock::now() - s0).count());
    }
    std::printf("fetch requests=%zu: round trip p50=%.0fus p99=%.0fus max=%.0fus\n", lat.size(),
                Pct(lat, 50), Pct(lat, 99), *std::max_element(lat.begin(), lat.end()));
    return 0;
}

int RunE2e(const Args& a) {
    const bool long_poll = a.poll == "long";
    std::vector<double> lat;
    lat.reserve(static_cast<std::size_t>(a.count));
    std::atomic<long> fetches{0};
    std::atomic<bool> failed{false};

    std::thread consumer([&] {
        mq::TcpClient c;
        if (!c.Connect(a.host, a.port)) {
            failed = true;
            return;
        }
        int64_t next = 0;
        int sleep_ms = 1;
        int corr = 0;
        while (static_cast<int>(lat.size()) < a.count && !failed) {
            mq::FetchRequest f;
            f.header.api_key = mq::ApiKey::Fetch;
            f.header.correlation_id = ++corr;
            f.topic = a.topic;
            f.offset = next;
            f.max_records = 1000;
            if (long_poll) {
                f.header.version = mq::kFetchVersionLongPoll;
                f.max_wait_ms = 1000;
            }
            std::vector<uint8_t> raw;
            mq::FetchResponse fr;
            fetches++;
            if (!Call(c, mq::SerializeFetchRequest(f), raw) ||
                !mq::DeserializeFetchResponse(raw.data(), raw.size(), fr)) {
                failed = true;
                return;
            }
            auto now = NowNs();
            for (const auto& m : fr.messages) {
                long long sent = 0;
                std::memcpy(&sent, m.value.data(), sizeof(sent));
                lat.push_back(static_cast<double>(now - sent) / 1000.0);  // ns -> us
                next = m.offset + 1;
            }
            if (fr.messages.empty() && !long_poll) {
                std::this_thread::sleep_for(std::chrono::milliseconds(sleep_ms));
                sleep_ms = std::min(sleep_ms * 2, 50);
            } else if (!fr.messages.empty()) {
                sleep_ms = 1;
            }
        }
    });

    mq::TcpClient p;
    if (!p.Connect(a.host, a.port)) return 1;
    std::vector<double> acks;
    auto due = Clock::now();
    for (int i = 0; i < a.count && !failed; ++i) {
        due += std::chrono::microseconds(a.interval_us);
        std::this_thread::sleep_until(due);
        mq::ProduceRequest req;
        req.header.api_key = mq::ApiKey::Produce;
        req.header.correlation_id = i;
        req.topic = a.topic;
        mq::Message m;
        long long sent = NowNs();
        m.value.resize(sizeof(sent));
        std::memcpy(m.value.data(), &sent, sizeof(sent));
        req.messages.push_back(std::move(m));
        std::vector<uint8_t> raw;
        if (!Call(p, mq::SerializeProduceRequest(req), raw)) failed = true;
        acks.push_back(static_cast<double>(NowNs() - sent) / 1000.0);
    }
    consumer.join();
    if (failed) {
        std::fprintf(stderr, "e2e failed\n");
        return 1;
    }
    std::printf("e2e poll=%s records=%zu interval=%dus: publish->deliver p50=%.0fus "
                "p99=%.0fus max=%.0fus (producer ack p50=%.0fus), %.2f fetch requests per record\n",
                a.poll.c_str(), lat.size(), a.interval_us, Pct(lat, 50), Pct(lat, 99),
                lat.empty() ? 0 : *std::max_element(lat.begin(), lat.end()), Pct(acks, 50),
                static_cast<double>(fetches.load()) / static_cast<double>(lat.size()));
    return 0;
}

}  // namespace

int main(int argc, char* argv[]) {
    if (argc < 2) Usage();
    Args a;
    a.mode = argv[1];
    for (int i = 2; i < argc; ++i) {
        std::string k = argv[i];
        if (i + 1 >= argc) Usage();
        std::string v = argv[++i];
        if (k == "--host") a.host = v;
        else if (k == "--port") a.port = std::atoi(v.c_str());
        else if (k == "--conns") a.conns = std::atoi(v.c_str());
        else if (k == "--requests") a.requests = std::atoi(v.c_str());
        else if (k == "--size") a.size = std::atoi(v.c_str());
        else if (k == "--count") a.count = std::atoi(v.c_str());
        else if (k == "--interval-us") a.interval_us = std::atoi(v.c_str());
        else if (k == "--poll") a.poll = v;
        else if (k == "--topic") a.topic = v;
        else Usage();
    }
    if (a.topic.empty()) {
        a.topic = "bench-" + std::to_string(Clock::now().time_since_epoch().count());
    }
    mq::Logger::Instance().SetLevel(mq::LogLevel::Error);
    mq::NetInit();
    int rc = a.mode == "produce" ? RunProduce(a)
             : a.mode == "e2e"     ? RunE2e(a)
             : a.mode == "fetch"   ? RunFetch(a)
                                   : (Usage(), 2);
    mq::NetCleanup();
    return rc;
}
