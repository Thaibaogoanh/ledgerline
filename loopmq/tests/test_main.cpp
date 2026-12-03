/// Simple unit tests — no external framework needed.
/// Run: cmake --build build && .\build\mq_tests.exe

#include <cassert>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <set>
#include <string>
#include <thread>
#include <vector>

#include "broker/broker.hpp"
#include "network/protocol.hpp"
#include "network/tcp.hpp"
#include "storage/state_store.hpp"

#include "common/crc.hpp"
#include "common/logger.hpp"
#include "message/batch.hpp"
#include "message/message.hpp"
#include "message/serialization.hpp"
#include "storage/partition.hpp"
#include "storage/segment.hpp"

namespace fs = std::filesystem;

// ---------- helpers ----------

static int tests_run = 0;
static int tests_passed = 0;

// Tests register themselves in a list; main() runs them in order.
// (They used to RUN inside the static constructors. That breaks as soon as a
// test starts a thread: with MinGW the new thread blocks in the CRT startup
// lock until static initialization is over, i.e. forever.)
struct TestCase {
    const char* name;
    void (*fn)();
};
static std::vector<TestCase>& Registry() {
    static std::vector<TestCase> r;
    return r;
}

#define TEST(name)                                             static void test_##name();                                 struct Register_##name {                                       Register_##name() {                                            Registry().push_back({#name, &test_##name});           }                                                      } register_##name;                                         static void test_##name()

#define ASSERT_EQ(a, b)                                    \
    do {                                                   \
        if ((a) != (b)) {                                  \
            std::fprintf(stderr,                           \
                "  ASSERT_EQ failed: %s:%d\n"              \
                "    LHS: %s\n    RHS: %s\n",              \
                __FILE__, __LINE__, #a, #b);               \
            std::abort();                                  \
        }                                                  \
    } while (0)

#define ASSERT_TRUE(cond)                                  \
    do {                                                   \
        if (!(cond)) {                                     \
            std::fprintf(stderr,                           \
                "  ASSERT_TRUE failed: %s:%d\n"            \
                "    condition: %s\n",                      \
                __FILE__, __LINE__, #cond);                \
            std::abort();                                  \
        }                                                  \
    } while (0)

static mq::Message MakeMsg(const std::string& key_str,
                            const std::string& val_str,
                            const std::string& topic = "test-topic",
                            int32_t partition = 0) {
    mq::Message m;
    m.key.assign(key_str.begin(), key_str.end());
    m.value.assign(val_str.begin(), val_str.end());
    m.topic = topic;
    m.partition = partition;
    m.timestamp_ms = 1700000000000LL;
    m.tags = {"tag-A", "tag-B"};
    return m;
}

static void CleanTestDir(const std::string& dir) {
    fs::remove_all(dir);
}

// ================================================================
// Test 1: CRC32
// ================================================================
TEST(crc32_known_value) {
    const char* input = "Hello, World!";
    auto crc = mq::Crc32(reinterpret_cast<const uint8_t*>(input),
                          std::strlen(input));
    // Known CRC32 for "Hello, World!" = 0xEC4AC3D0
    ASSERT_EQ(crc, 0xEC4AC3D0u);
}

TEST(crc32_empty) {
    auto crc = mq::Crc32(nullptr, 0);
    ASSERT_EQ(crc, 0x00000000u);
}

// ================================================================
// Test 2: Message Serialization
// ================================================================
TEST(serialize_deserialize_roundtrip) {
    auto original = MakeMsg("user-42", "order-placed", "orders", 3);
    original.offset = 100;
    original.timestamp_ms = 1700000000000LL;

    auto bytes = mq::Serialize(original);
    ASSERT_TRUE(bytes.size() > 40);

    mq::Message decoded;
    bool ok = mq::Deserialize(bytes, decoded);
    ASSERT_TRUE(ok);

    ASSERT_EQ(decoded.topic, original.topic);
    ASSERT_EQ(decoded.partition, original.partition);
    ASSERT_EQ(decoded.offset, original.offset);
    ASSERT_EQ(decoded.timestamp_ms, original.timestamp_ms);
    ASSERT_EQ(decoded.key, original.key);
    ASSERT_EQ(decoded.value, original.value);
    ASSERT_EQ(decoded.tags.size(), original.tags.size());
    ASSERT_EQ(decoded.tags[0], "tag-A");
    ASSERT_EQ(decoded.tags[1], "tag-B");
}

TEST(deserialize_corrupt_data) {
    auto original = MakeMsg("k", "v");
    auto bytes = mq::Serialize(original);
    // Corrupt one byte in the payload
    bytes[12] ^= 0xFF;
    mq::Message decoded;
    bool ok = mq::Deserialize(bytes, decoded);
    ASSERT_TRUE(!ok);  // CRC mismatch
}

TEST(deserialize_truncated_data) {
    mq::Message decoded;
    uint8_t tiny[10] = {};
    bool ok = mq::Deserialize(tiny, 10, decoded);
    ASSERT_TRUE(!ok);
}

TEST(peek_record_size) {
    auto msg = MakeMsg("k", "v");
    auto bytes = mq::Serialize(msg);
    uint32_t size = mq::PeekRecordSize(bytes.data(), bytes.size());
    ASSERT_TRUE(size > 0);
    ASSERT_EQ(size + 4, static_cast<uint32_t>(bytes.size()));
}

// ================================================================
// Test 3: Message Validation
// ================================================================
TEST(validate_message) {
    auto valid = MakeMsg("k", "v");
    ASSERT_TRUE(mq::ValidateMessage(valid));

    mq::Message empty_val;
    empty_val.topic = "t";
    ASSERT_TRUE(!mq::ValidateMessage(empty_val));

    mq::Message empty_topic;
    empty_topic.value = {1, 2, 3};
    ASSERT_TRUE(!mq::ValidateMessage(empty_topic));
}

// ================================================================
// Test 4: MessageBatch
// ================================================================
TEST(batch_add_and_ready_by_size) {
    // The first Add always succeeds (even if msg is larger than max_bytes).
    // Subsequent Add calls fail if bytes + new_msg_bytes > max_bytes.
    // IsReady() returns true when bytes >= max_bytes.
    // So a single large message makes IsReady() true.
    mq::MessageBatch batch(10, 5000);
    auto big = MakeMsg("k", "this-is-a-big-value");  // key=1 + val=19 = 20 > 10
    ASSERT_TRUE(batch.Add(big));  // first Add always succeeds
    ASSERT_TRUE(batch.IsReady()); // 20 >= 10

    auto drained = batch.Drain();
    ASSERT_EQ(drained.size(), static_cast<std::size_t>(1));
    ASSERT_EQ(batch.Bytes(), static_cast<std::size_t>(0));
}

TEST(batch_add_reject_when_full) {
    mq::MessageBatch batch(20, 500000);
    // msg1: key "a"(1) + val "hello"(5) = 6B
    ASSERT_TRUE(batch.Add(MakeMsg("a", "hello")));
    ASSERT_TRUE(!batch.IsReady());  // 6 < 20

    // msg2: key "b"(1) + val "world"(5) = 6B, total 12 <= 20
    ASSERT_TRUE(batch.Add(MakeMsg("b", "world")));
    ASSERT_TRUE(!batch.IsReady());  // 12 < 20

    // msg3: key "c"(1) + val "12345678901"(11) = 12B, total 24 > 20 → REJECT
    bool added = batch.Add(MakeMsg("c", "12345678901"));
    ASSERT_TRUE(!added);  // rejected

    // Batch still has 2 messages
    auto drained = batch.Drain();
    ASSERT_EQ(drained.size(), static_cast<std::size_t>(2));
}

// ================================================================
// Test 5: Segment (disk-based)
// ================================================================
TEST(segment_append_and_read) {
    const std::string test_dir = "test_data_segment";
    CleanTestDir(test_dir);
    fs::create_directories(test_dir);

    {
        mq::Segment seg(test_dir + "/00000000.log", 0);

        // Append 50 messages
        for (int i = 0; i < 50; ++i) {
            auto m = MakeMsg("key-" + std::to_string(i),
                             "value-" + std::to_string(i));
            mq::Offset off = seg.Append(m);
            ASSERT_EQ(off, static_cast<mq::Offset>(i));
        }

        ASSERT_EQ(seg.NextOffset(), 50LL);
        ASSERT_TRUE(seg.FileSize() > 0);

        // Read from offset 25
        auto msgs = seg.ReadFrom(25, 100);
        ASSERT_EQ(msgs.size(), static_cast<std::size_t>(25));
        ASSERT_EQ(msgs[0].offset, 25LL);

        // Read from offset 0, limit 10
        auto first10 = seg.ReadFrom(0, 10);
        ASSERT_EQ(first10.size(), static_cast<std::size_t>(10));
    }

    // Re-open: index rebuild
    {
        mq::Segment seg2(test_dir + "/00000000.log", 0);
        ASSERT_EQ(seg2.NextOffset(), 50LL);

        auto all = seg2.ReadFrom(0, 100);
        ASSERT_EQ(all.size(), static_cast<std::size_t>(50));

        // Append more after rebuild
        auto m = MakeMsg("after-rebuild", "data");
        mq::Offset off = seg2.Append(m);
        ASSERT_EQ(off, 50LL);
    }

    CleanTestDir(test_dir);
}

// ================================================================
// Test 6: Partition (segment rolling + cross-segment fetch)
// ================================================================
TEST(partition_rolling_and_fetch) {
    const std::string test_dir = "test_data_partition";
    CleanTestDir(test_dir);

    {
        // Small segment size to force rolling
        mq::PartitionLog part("test-topic", 0, test_dir, 512);

        // Append enough messages to trigger segment rolling
        for (int i = 0; i < 100; ++i) {
            auto m = MakeMsg("k" + std::to_string(i),
                             "payload-" + std::to_string(i));
            part.Append(m);
        }

        // Should have multiple segments
        ASSERT_TRUE(part.SegmentCount() > 1);
        std::printf("    segments created: %zu\n", part.SegmentCount());

        // Fetch all from offset 0
        auto all = part.Fetch(0, 200);
        ASSERT_EQ(all.size(), static_cast<std::size_t>(100));

        // Fetch from middle
        auto mid = part.Fetch(50, 200);
        ASSERT_EQ(mid.size(), static_cast<std::size_t>(50));
        ASSERT_EQ(mid[0].offset, 50LL);

        // Fetch with limit
        auto limited = part.Fetch(0, 10);
        ASSERT_EQ(limited.size(), static_cast<std::size_t>(10));
    }

    CleanTestDir(test_dir);
}

// ================================================================
// Test 7: Retention
// ================================================================
TEST(partition_retention) {
    const std::string test_dir = "test_data_retention";
    CleanTestDir(test_dir);

    {
        // Very small segments
        mq::PartitionLog part("retention-topic", 0, test_dir, 256);

        for (int i = 0; i < 50; ++i) {
            auto m = MakeMsg("k", "v");
            m.timestamp_ms = 1000LL;  // very old timestamp
            part.Append(m);
        }

        std::size_t before = part.SegmentCount();
        ASSERT_TRUE(before > 1);

        // Clean with 0ms retention — everything is expired
        int removed = part.CleanExpiredSegments(0);
        std::printf("    removed %d segments (was %zu)\n", removed, before);
        ASSERT_TRUE(removed > 0);
        // At least the active segment should remain
        ASSERT_TRUE(part.SegmentCount() >= 1);
    }

    CleanTestDir(test_dir);
}

// ================================================================
// main
// ================================================================
// ================================================================
// Durability & recovery regression tests
// Mỗi test mô phỏng một lần broker khởi động lại sau sự cố.
// ================================================================

// Bug 1: crash giữa lúc ghi để lại nửa record cuối file. Khi mở lại, phải cắt
// phần rác đó; nếu không, record mới bị ghi nối sau rác và mất ở lần restart sau.
TEST(segment_recovers_from_torn_tail) {
    const std::string dir = "test_data_torn";
    CleanTestDir(dir);
    fs::create_directories(dir);
    const std::string path = dir + "/00000000000000000000.log";

    {
        mq::Segment seg(path, 0);
        for (int i = 0; i < 3; ++i) {
            ASSERT_EQ(seg.Append(MakeMsg("k" + std::to_string(i), "v")), i);
        }
        seg.Close();
    }
    {
        // Mô phỏng torn write: chỉ nửa đầu của một record kịp xuống đĩa.
        auto rec = mq::Serialize(MakeMsg("torn", "this-record-is-cut-in-half"));
        std::ofstream out(path, std::ios::binary | std::ios::app);
        out.write(reinterpret_cast<const char*>(rec.data()),
                  static_cast<std::streamsize>(rec.size() / 2));
    }
    {
        mq::Segment seg(path, 0);
        ASSERT_EQ(seg.NextOffset(), 3);
        ASSERT_EQ(seg.Append(MakeMsg("after-crash", "v")), 3);
        auto msgs = seg.ReadFrom(0, 100);
        ASSERT_EQ(msgs.size(), static_cast<std::size_t>(4));
        seg.Close();
    }
    {
        mq::Segment seg(path, 0);  // khởi động lại lần nữa
        auto msgs = seg.ReadFrom(0, 100);
        ASSERT_EQ(msgs.size(), static_cast<std::size_t>(4));
        ASSERT_EQ(msgs.back().offset, 3);
        ASSERT_EQ(std::string(msgs.back().key.begin(), msgs.back().key.end()),
                  std::string("after-crash"));
    }

    CleanTestDir(dir);
}

// Bug 2: khi khởi động lại, mọi segment phải được nạp, không chỉ segment 0.
// Nếu không, message ở các segment sau không đọc được và offset bị cấp trùng.
TEST(partition_restart_loads_all_segments) {
    const std::string dir = "test_data_restart";
    CleanTestDir(dir);

    {
        mq::PartitionLog part("restart-topic", 0, dir, 256);
        for (int i = 0; i < 50; ++i) {
            ASSERT_EQ(part.Append(MakeMsg("k", "v" + std::to_string(i))), i);
        }
        ASSERT_TRUE(part.SegmentCount() > 2);
    }
    {
        mq::PartitionLog part("restart-topic", 0, dir, 256);
        auto all = part.Fetch(0, 1000);
        ASSERT_EQ(all.size(), static_cast<std::size_t>(50));
        for (std::size_t i = 0; i < all.size(); ++i) {
            ASSERT_EQ(all[i].offset, static_cast<mq::Offset>(i));
        }
        ASSERT_EQ(part.Append(MakeMsg("k", "after-restart")), 50);
    }

    CleanTestDir(dir);
}

// Bug 3: retention đã xóa segment 0 thì khởi động lại vẫn phải tiếp tục offset,
// không được quay về 0 (consumer sẽ đọc nhầm dữ liệu mới thành dữ liệu cũ).
TEST(partition_restart_after_retention_keeps_offsets) {
    const std::string dir = "test_data_restart_retention";
    CleanTestDir(dir);

    {
        mq::PartitionLog part("retention-restart", 0, dir, 256);
        for (int i = 0; i < 50; ++i) {
            auto m = MakeMsg("k", "v");
            m.timestamp_ms = 1000LL;  // rất cũ → hết hạn
            part.Append(m);
        }
        ASSERT_TRUE(part.CleanExpiredSegments(0) > 0);
    }
    {
        mq::PartitionLog part("retention-restart", 0, dir, 256);
        ASSERT_EQ(part.Append(MakeMsg("k", "after-restart")), 50);
    }

    CleanTestDir(dir);
}

// FsyncPolicy: kiểm tra số lần fsync thật sự được gọi, và in chi phí từng chế độ.
TEST(segment_fsync_policy) {
    const std::string dir = "test_data_fsync";
    CleanTestDir(dir);
    fs::create_directories(dir);

    {
        mq::Segment seg(dir + "/every.log", 0, mq::FsyncPolicy::EveryAppend);
        for (int i = 0; i < 3; ++i) seg.Append(MakeMsg("k", "v"));
        ASSERT_EQ(seg.SyncCount(), static_cast<std::size_t>(3));
    }
    {
        mq::Segment seg(dir + "/onflush.log", 0, mq::FsyncPolicy::OnFlush);
        for (int i = 0; i < 3; ++i) seg.Append(MakeMsg("k", "v"));
        ASSERT_EQ(seg.SyncCount(), static_cast<std::size_t>(0));
        ASSERT_TRUE(seg.Flush());
        ASSERT_EQ(seg.SyncCount(), static_cast<std::size_t>(1));
    }
    {
        mq::Segment seg(dir + "/never.log", 0, mq::FsyncPolicy::Never);
        for (int i = 0; i < 3; ++i) seg.Append(MakeMsg("k", "v"));
        ASSERT_TRUE(seg.Flush());
        ASSERT_EQ(seg.SyncCount(), static_cast<std::size_t>(0));
    }

    // Đo nhanh (không phải benchmark chính thức): 200 lần append mỗi chế độ.
    const struct { const char* name; mq::FsyncPolicy p; } modes[] = {
        {"Never", mq::FsyncPolicy::Never},
        {"OnFlush (1 fsync/batch)", mq::FsyncPolicy::OnFlush},
        {"EveryAppend", mq::FsyncPolicy::EveryAppend},
    };
    for (const auto& mode : modes) {
        mq::Segment seg(dir + "/bench-" + std::to_string(static_cast<int>(mode.p)) + ".log",
                        0, mode.p);
        auto t0 = std::chrono::steady_clock::now();
        for (int i = 0; i < 200; ++i) seg.Append(MakeMsg("k", "value-128-bytes-ish"));
        seg.Flush();
        auto us = std::chrono::duration_cast<std::chrono::microseconds>(
                      std::chrono::steady_clock::now() - t0).count();
        std::printf("    %-24s 200 appends: %8lld us (%.0f appends/s)\n", mode.name,
                    static_cast<long long>(us), 200.0 * 1e6 / static_cast<double>(us + 1));
    }

    CleanTestDir(dir);
}

// ================================================================
// Phase 3: offsets survive restarts, OffsetFetch, concurrent producers
// ================================================================

TEST(state_store_atomic_replace_survives_reopen) {
    const std::string dir = "test_data_state";
    CleanTestDir(dir);
    {
        mq::StateStore st(dir + "/offsets.dat");  // creates the directory itself
        ASSERT_TRUE(st.SaveOffset("g1", "t", 0, 10));
        ASSERT_TRUE(st.SaveOffset("g1", "t", 0, 42));  // overwrite
        ASSERT_TRUE(st.SaveOffset("g2", "t", 3, 7));
    }
    // A crash between "write tmp" and "rename" leaves a stray .tmp file:
    // it must be ignored, the last renamed file wins.
    {
        std::ofstream junk(dir + "/offsets.dat.tmp", std::ios::trunc);
        junk << "g1|t|0|999999\n";
    }
    mq::StateStore again(dir + "/offsets.dat");
    ASSERT_EQ(again.LoadOffset("g1", "t", 0), 42);
    ASSERT_EQ(again.LoadOffset("g2", "t", 3), 7);
    ASSERT_EQ(again.LoadOffset("nobody", "t", 0), -1);
    CleanTestDir(dir);
}

TEST(protocol_offset_fetch_roundtrip) {
    mq::OffsetFetchRequest req;
    req.header.api_key = mq::ApiKey::OffsetFetch;
    req.header.correlation_id = 77;
    req.group_id = "ledger";
    req.topic = "trading-executions";
    req.partition = 2;
    auto framed = mq::SerializeOffsetFetchRequest(req);
    mq::OffsetFetchRequest got;
    ASSERT_TRUE(mq::DeserializeOffsetFetchRequest(framed.data() + 4, framed.size() - 4, got));
    ASSERT_EQ(got.header.correlation_id, 77);
    ASSERT_EQ(got.group_id, std::string("ledger"));
    ASSERT_EQ(got.topic, std::string("trading-executions"));
    ASSERT_EQ(got.partition, 2);

    mq::OffsetFetchResponse resp;
    resp.header.correlation_id = 77;
    resp.offset = 123456789012LL;
    auto rf = mq::SerializeOffsetFetchResponse(resp);
    mq::OffsetFetchResponse back;
    ASSERT_TRUE(mq::DeserializeOffsetFetchResponse(rf.data() + 4, rf.size() - 4, back));
    ASSERT_EQ(back.offset, 123456789012LL);
}

namespace {

std::vector<uint8_t> RoundTrip(mq::TcpClient& c, const std::vector<uint8_t>& frame) {
    std::vector<uint8_t> out;
    ASSERT_TRUE(c.SendFrame(frame));
    ASSERT_TRUE(c.RecvFrame(out));
    return out;
}

}  // namespace

TEST(broker_over_tcp_concurrent_producers_and_offsets) {
    const std::string dir = "test_data_broker";
    CleanTestDir(dir);
    const int port = 19392;
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = port;
        cfg.fsync_policy = mq::FsyncPolicy::Never;  // speed; durability is tested elsewhere
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());

        // 4 connections x 25 requests x 2 messages each, all to one partition.
        // Before the per-partition mutex this was a data race on the segment.
        const int kThreads = 4, kReqs = 25, kBatch = 2;
        std::vector<std::vector<int64_t>> bases(kThreads);
        std::vector<std::thread> threads;
        for (int t = 0; t < kThreads; ++t) {
            threads.emplace_back([&, t] {
                mq::TcpClient c;
                ASSERT_TRUE(c.Connect("127.0.0.1", port));
                for (int r = 0; r < kReqs; ++r) {
                    mq::ProduceRequest req;
                    req.header.api_key = mq::ApiKey::Produce;
                    req.header.correlation_id = t * 1000 + r;
                    req.topic = "exec";
                    req.partition = 0;
                    for (int b = 0; b < kBatch; ++b) {
                        req.messages.push_back(MakeMsg("k", std::to_string(t) + ":" +
                                                                std::to_string(r) + ":" +
                                                                std::to_string(b), "exec"));
                    }
                    auto raw = RoundTrip(c, mq::SerializeProduceRequest(req));
                    mq::ProduceResponse resp;
                    ASSERT_TRUE(mq::DeserializeProduceResponse(raw.data(), raw.size(), resp));
                    ASSERT_EQ(resp.header.correlation_id, t * 1000 + r);
                    ASSERT_EQ(resp.count, kBatch);
                    bases[t].push_back(resp.base_offset);
                }
                c.Close();
            });
        }
        for (auto& th : threads) th.join();

        // Every batch got a distinct, contiguous range: the bases are a
        // permutation of 0, 2, 4, ..., 198.
        std::set<int64_t> all;
        for (auto& v : bases) all.insert(v.begin(), v.end());
        ASSERT_EQ(all.size(), static_cast<std::size_t>(kThreads * kReqs));
        int64_t expect = 0;
        for (auto b : all) {
            ASSERT_EQ(b, expect);
            expect += kBatch;
        }

        mq::TcpClient c;
        ASSERT_TRUE(c.Connect("127.0.0.1", port));

        // Each fetched message's value matches the batch it was produced in.
        mq::FetchRequest f;
        f.header.api_key = mq::ApiKey::Fetch;
        f.header.correlation_id = 5;
        f.topic = "exec";
        f.offset = 0;
        f.max_records = 1000;
        auto raw = RoundTrip(c, mq::SerializeFetchRequest(f));
        mq::FetchResponse fr;
        ASSERT_TRUE(mq::DeserializeFetchResponse(raw.data(), raw.size(), fr));
        ASSERT_EQ(fr.messages.size(), static_cast<std::size_t>(kThreads * kReqs * kBatch));
        for (std::size_t i = 0; i + 1 < fr.messages.size(); i += 2) {
            std::string a(fr.messages[i].value.begin(), fr.messages[i].value.end());
            std::string b(fr.messages[i + 1].value.begin(), fr.messages[i + 1].value.end());
            ASSERT_EQ(a.substr(0, a.size() - 1), b.substr(0, b.size() - 1));  // same "t:r:"
            ASSERT_EQ(fr.messages[i].offset, static_cast<int64_t>(i));
        }

        // Never-committed group -> -1; after a commit -> that offset.
        mq::OffsetFetchRequest of;
        of.header.api_key = mq::ApiKey::OffsetFetch;
        of.header.correlation_id = 6;
        of.group_id = "ledger";
        of.topic = "exec";
        raw = RoundTrip(c, mq::SerializeOffsetFetchRequest(of));
        mq::OffsetFetchResponse ofr;
        ASSERT_TRUE(mq::DeserializeOffsetFetchResponse(raw.data(), raw.size(), ofr));
        ASSERT_EQ(ofr.header.correlation_id, 6);
        ASSERT_EQ(ofr.offset, -1);

        mq::CommitOffsetRequest co;
        co.header.api_key = mq::ApiKey::CommitOffset;
        co.header.correlation_id = 7;
        co.group_id = "ledger";
        co.topic = "exec";
        co.offset = 120;
        raw = RoundTrip(c, mq::SerializeCommitOffsetRequest(co));
        mq::CommitOffsetResponse cr;
        ASSERT_TRUE(mq::DeserializeCommitOffsetResponse(raw.data(), raw.size(), cr));
        ASSERT_TRUE(cr.header.error == mq::ErrorCode::Ok);

        raw = RoundTrip(c, mq::SerializeOffsetFetchRequest(of));
        ASSERT_TRUE(mq::DeserializeOffsetFetchResponse(raw.data(), raw.size(), ofr));
        ASSERT_EQ(ofr.offset, 120);

        // Unknown api key: an error response with our correlation id, not silence.
        std::vector<uint8_t> bogus;
        mq::BufPutI16(bogus, 42);  // api key
        mq::BufPutI16(bogus, 1);   // version
        mq::BufPutI32(bogus, 99);  // correlation id
        raw = RoundTrip(c, mq::FrameMessage(bogus));
        ASSERT_EQ(mq::BufGetI32(raw.data()), 99);
        ASSERT_EQ(mq::BufGetI16(raw.data() + 4),
                  static_cast<int16_t>(mq::ErrorCode::InvalidRequest));

        // Stop() with a client still connected must return (shutdown wakes recv).
        broker.Stop();
        c.Close();
    }
    {
        // Restart on the same directory: log and committed offset are both back.
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = port + 1;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        mq::TcpClient c;
        ASSERT_TRUE(c.Connect("127.0.0.1", port + 1));
        mq::OffsetFetchRequest of;
        of.header.api_key = mq::ApiKey::OffsetFetch;
        of.group_id = "ledger";
        of.topic = "exec";
        auto raw = RoundTrip(c, mq::SerializeOffsetFetchRequest(of));
        mq::OffsetFetchResponse ofr;
        ASSERT_TRUE(mq::DeserializeOffsetFetchResponse(raw.data(), raw.size(), ofr));
        ASSERT_EQ(ofr.offset, 120);

        mq::FetchRequest f;
        f.header.api_key = mq::ApiKey::Fetch;
        f.topic = "exec";
        f.offset = 120;
        f.max_records = 1000;
        raw = RoundTrip(c, mq::SerializeFetchRequest(f));
        mq::FetchResponse fr;
        ASSERT_TRUE(mq::DeserializeFetchResponse(raw.data(), raw.size(), fr));
        ASSERT_EQ(fr.messages.size(), static_cast<std::size_t>(80));
        ASSERT_EQ(fr.messages.front().offset, 120);
        c.Close();
        broker.Stop();
    }
    CleanTestDir(dir);
}

int main() {
    mq::Logger::Instance().SetLevel(mq::LogLevel::Warn);  // quiet during tests
    std::printf("\n========================================\n");
    std::printf("  MQ Unit Tests\n");
    std::printf("========================================\n\n");

    for (const auto& t : Registry()) {
        std::printf("  [RUN ] %s\n", t.name);
        std::fflush(stdout);
        ++tests_run;
        t.fn();
        ++tests_passed;
        std::printf("  [PASS] %s\n", t.name);
    }
    std::printf("\n========================================\n");
    std::printf("  Results: %d / %d passed\n", tests_passed, tests_run);
    std::printf("========================================\n");

    return (tests_passed == tests_run) ? 0 : 1;
}
