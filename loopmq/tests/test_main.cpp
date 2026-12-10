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
#include "test_framework.hpp"

namespace fs = std::filesystem;

// ---------- helpers ----------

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

// ================================================================
// Phase 4: event loop, group commit, durable watermark, long-poll
// ================================================================

namespace {

using SteadyClock = std::chrono::steady_clock;

long long MsSince(SteadyClock::time_point t0) {
    return std::chrono::duration_cast<std::chrono::milliseconds>(SteadyClock::now() - t0)
        .count();
}

mq::ProduceResponse Produce(mq::TcpClient& c, const std::string& topic, int corr,
                            const std::string& value) {
    mq::ProduceRequest req;
    req.header.api_key = mq::ApiKey::Produce;
    req.header.correlation_id = corr;
    req.topic = topic;
    req.messages.push_back(MakeMsg("k", value, topic));
    auto raw = RoundTrip(c, mq::SerializeProduceRequest(req));
    mq::ProduceResponse resp;
    ASSERT_TRUE(mq::DeserializeProduceResponse(raw.data(), raw.size(), resp));
    ASSERT_EQ(resp.header.correlation_id, corr);
    return resp;
}

mq::FetchResponse Fetch(mq::TcpClient& c, const std::string& topic, int64_t offset,
                        int wait_ms, int corr = 1) {
    mq::FetchRequest f;
    f.header.api_key = mq::ApiKey::Fetch;
    f.header.correlation_id = corr;
    if (wait_ms > 0) f.header.version = mq::kFetchVersionLongPoll;
    f.topic = topic;
    f.offset = offset;
    f.max_records = 1000;
    f.max_wait_ms = wait_ms;
    auto raw = RoundTrip(c, mq::SerializeFetchRequest(f));
    mq::FetchResponse fr;
    ASSERT_TRUE(mq::DeserializeFetchResponse(raw.data(), raw.size(), fr));
    ASSERT_EQ(fr.header.correlation_id, corr);
    return fr;
}

}  // namespace

TEST(protocol_fetch_v2_carries_max_wait) {
    mq::FetchRequest f;
    f.header.api_key = mq::ApiKey::Fetch;
    f.header.version = mq::kFetchVersionLongPoll;
    f.header.correlation_id = 9;
    f.topic = "t";
    f.offset = 5;
    f.max_records = 10;
    f.max_wait_ms = 1234;
    auto raw = mq::SerializeFetchRequest(f);
    mq::FetchRequest back;
    ASSERT_TRUE(mq::DeserializeFetchRequest(raw.data() + 4, raw.size() - 4, back));
    ASSERT_EQ(back.max_wait_ms, 1234);
    ASSERT_EQ(back.offset, 5);

    // v1 has no such field (4 bytes shorter) and means "answer now".
    const std::size_t v2_size = raw.size();
    f.header.version = 1;
    raw = mq::SerializeFetchRequest(f);
    ASSERT_EQ(raw.size() + 4, v2_size);
    ASSERT_TRUE(mq::DeserializeFetchRequest(raw.data() + 4, raw.size() - 4, back));
    ASSERT_EQ(back.max_wait_ms, 0);
}

TEST(partition_sync_covers_all_appends_with_one_fsync) {
    const std::string dir = "test_data_group_sync";
    CleanTestDir(dir);
    {
        mq::PartitionLog log("t", 0, dir, 64 * 1024 * 1024, mq::FsyncPolicy::OnFlush);
        for (int i = 0; i < 50; ++i) log.Append(MakeMsg("k", "v" + std::to_string(i)));
        auto r = log.Sync();
        ASSERT_TRUE(r.ok);
        ASSERT_EQ(r.durable_end, 50);
        ASSERT_EQ(log.SyncCalls(), static_cast<std::size_t>(1));  // 50 appends, 1 fsync
        auto again = log.Sync();  // nothing new: no fsync at all
        ASSERT_EQ(again.durable_end, 50);
        ASSERT_EQ(log.SyncCalls(), static_cast<std::size_t>(1));
        // Fetch respects an end bound (the broker's visibility watermark).
        ASSERT_EQ(log.Fetch(0, 1000, 20).size(), static_cast<std::size_t>(20));
        ASSERT_EQ(log.Fetch(45, 1000, 20).size(), static_cast<std::size_t>(0));
    }
    CleanTestDir(dir);
}

TEST(broker_group_commit_many_producers_share_fsyncs) {
    const std::string dir = "test_data_group_commit";
    CleanTestDir(dir);
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = 0;
        cfg.fsync_policy = mq::FsyncPolicy::EveryAppend;
        // Make each fsync round take >= 2 ms so the other producers reliably
        // arrive during it; real disks give the same effect for free.
        cfg.debug_sync_delay_ms = 2;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        const int port = broker.Port();

        const int kThreads = 8, kReqs = 40;
        std::vector<std::vector<int64_t>> offsets(kThreads);
        std::vector<std::thread> threads;
        for (int t = 0; t < kThreads; ++t) {
            threads.emplace_back([&, t] {
                mq::TcpClient c;
                ASSERT_TRUE(c.Connect("127.0.0.1", port));
                for (int r = 0; r < kReqs; ++r) {
                    auto resp = Produce(c, "gc", t * 1000 + r, std::to_string(t));
                    ASSERT_TRUE(resp.header.error == mq::ErrorCode::Ok);
                    offsets[t].push_back(resp.base_offset);
                }
            });
        }
        for (auto& th : threads) th.join();

        std::set<int64_t> all;
        for (auto& v : offsets) all.insert(v.begin(), v.end());
        ASSERT_EQ(all.size(), static_cast<std::size_t>(kThreads * kReqs));
        ASSERT_EQ(*all.rbegin(), static_cast<int64_t>(kThreads * kReqs - 1));

        auto st = broker.GetStats();
        std::printf("    %d produce requests -> %llu fsyncs (%.1f requests per fsync), backend %s\n",
                    kThreads * kReqs, static_cast<unsigned long long>(st.partition_fsyncs),
                    static_cast<double>(kThreads * kReqs) / static_cast<double>(st.partition_fsyncs),
                    st.io_backend);
        ASSERT_EQ(st.produce_requests, static_cast<uint64_t>(kThreads * kReqs));
        ASSERT_TRUE(st.partition_fsyncs > 0);
        // The point of group commit: far fewer fsyncs than ACKed requests.
        ASSERT_TRUE(st.partition_fsyncs * 2 <= st.produce_requests);
        broker.Stop();
    }
    {
        // Every ACKed record is there after a restart.
        mq::PartitionLog log("gc", 0, dir);
        ASSERT_EQ(log.NextOffset(), static_cast<int64_t>(8 * 40));
    }
    CleanTestDir(dir);
}

TEST(broker_consumer_never_sees_records_before_fsync) {
    const std::string dir = "test_data_watermark";
    CleanTestDir(dir);
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = 0;
        cfg.fsync_policy = mq::FsyncPolicy::EveryAppend;
        cfg.debug_sync_delay_ms = 400;  // a wide "written but not durable" window
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        const int port = broker.Port();

        auto t0 = SteadyClock::now();
        std::thread producer([&] {
            mq::TcpClient c;
            ASSERT_TRUE(c.Connect("127.0.0.1", port));
            auto resp = Produce(c, "wm", 1, "x");
            ASSERT_EQ(resp.base_offset, 0);
            ASSERT_TRUE(MsSince(t0) >= 350);  // ACK only after the (delayed) fsync
        });
        std::this_thread::sleep_for(std::chrono::milliseconds(120));

        mq::TcpClient c;
        ASSERT_TRUE(c.Connect("127.0.0.1", port));
        // The record is already write()n to the segment file, but not fsynced:
        // a crash now could lose it, so no consumer may see it yet.
        ASSERT_EQ(Fetch(c, "wm", 0, 0).messages.size(), static_cast<std::size_t>(0));
        producer.join();
        ASSERT_EQ(Fetch(c, "wm", 0, 0).messages.size(), static_cast<std::size_t>(1));
        broker.Stop();
    }
    CleanTestDir(dir);
}

TEST(broker_long_poll_fetch_wakes_on_data_and_times_out) {
    const std::string dir = "test_data_long_poll";
    CleanTestDir(dir);
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = 0;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        const int port = broker.Port();

        // 1. Parked fetch is answered as soon as a record is durable.
        long long waited = -1;
        std::size_t got = 0;
        std::thread consumer([&] {
            mq::TcpClient c;
            ASSERT_TRUE(c.Connect("127.0.0.1", port));
            auto t0 = SteadyClock::now();
            auto fr = Fetch(c, "lp", 0, 5000, 42);
            waited = MsSince(t0);
            got = fr.messages.size();
        });
        std::this_thread::sleep_for(std::chrono::milliseconds(150));
        mq::TcpClient p;
        ASSERT_TRUE(p.Connect("127.0.0.1", port));
        Produce(p, "lp", 7, "hello");
        consumer.join();
        std::printf("    parked fetch answered after %lld ms (produce at ~150 ms)\n", waited);
        ASSERT_EQ(got, static_cast<std::size_t>(1));
        ASSERT_TRUE(waited >= 100 && waited < 3000);

        // 2. Nothing arrives: an empty answer at max_wait_ms, not before.
        auto t0 = SteadyClock::now();
        auto fr = Fetch(p, "lp", 1, 250, 43);
        long long elapsed = MsSince(t0);
        ASSERT_EQ(fr.messages.size(), static_cast<std::size_t>(0));
        ASSERT_TRUE(elapsed >= 240 && elapsed < 3000);

        // 3. A consumer that disconnects while parked: the broker drops the
        //    answer when the timer fires and keeps serving everyone else.
        {
            mq::TcpClient gone;
            ASSERT_TRUE(gone.Connect("127.0.0.1", port));
            mq::FetchRequest f;
            f.header.api_key = mq::ApiKey::Fetch;
            f.header.version = mq::kFetchVersionLongPoll;
            f.topic = "lp";
            f.offset = 99;
            f.max_records = 10;
            f.max_wait_ms = 100;
            ASSERT_TRUE(gone.SendFrame(mq::SerializeFetchRequest(f)));
            gone.Close();
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(200));
        ASSERT_EQ(Fetch(p, "lp", 0, 0, 44).messages.size(), static_cast<std::size_t>(1));

        auto st = broker.GetStats();
        ASSERT_EQ(st.fetch_parked, static_cast<uint64_t>(3));
        ASSERT_EQ(st.fetch_woken, static_cast<uint64_t>(1));
        ASSERT_EQ(st.fetch_timed_out, static_cast<uint64_t>(2));

        // 4. Stop() returns with a fetch still parked and its client connected.
        mq::TcpClient parked;
        ASSERT_TRUE(parked.Connect("127.0.0.1", port));
        mq::FetchRequest f;
        f.header.api_key = mq::ApiKey::Fetch;
        f.header.version = mq::kFetchVersionLongPoll;
        f.topic = "lp";
        f.offset = 99;
        f.max_records = 10;
        f.max_wait_ms = 30000;
        ASSERT_TRUE(parked.SendFrame(mq::SerializeFetchRequest(f)));
        std::this_thread::sleep_for(std::chrono::milliseconds(50));
        auto t1 = SteadyClock::now();
        broker.Stop();
        ASSERT_TRUE(MsSince(t1) < 2000);
        std::vector<uint8_t> none;
        ASSERT_TRUE(!parked.RecvFrame(none));  // connection closed, no answer
    }
    CleanTestDir(dir);
}

TEST(broker_pipelined_requests_answered_in_order) {
    const std::string dir = "test_data_pipeline";
    CleanTestDir(dir);
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = 0;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        mq::TcpClient c;
        ASSERT_TRUE(c.Connect("127.0.0.1", broker.Port()));

        // Write 20 requests in one go WITHOUT reading: Produce (slow path,
        // waits for fsync) and Metadata (fast path) interleaved. Responses
        // must come back in request order anyway.
        std::vector<uint8_t> burst;
        for (int i = 0; i < 20; ++i) {
            std::vector<uint8_t> frame;
            if (i % 2 == 0) {
                mq::ProduceRequest req;
                req.header.api_key = mq::ApiKey::Produce;
                req.header.correlation_id = 100 + i;
                req.topic = "pipe";
                req.messages.push_back(MakeMsg("k", std::to_string(i), "pipe"));
                frame = mq::SerializeProduceRequest(req);
            } else {
                mq::MetadataRequest req;
                req.header.api_key = mq::ApiKey::Metadata;
                req.header.correlation_id = 100 + i;
                frame = mq::SerializeMetadataRequest(req);
            }
            burst.insert(burst.end(), frame.begin(), frame.end());
        }
        ASSERT_TRUE(c.SendFrame(burst));
        for (int i = 0; i < 20; ++i) {
            std::vector<uint8_t> raw;
            ASSERT_TRUE(c.RecvFrame(raw));
            ASSERT_EQ(mq::BufGetI32(raw.data()), 100 + i);
        }

        // A garbage length prefix closes that connection only.
        mq::TcpClient bad;
        ASSERT_TRUE(bad.Connect("127.0.0.1", broker.Port()));
        std::vector<uint8_t> junk = {0xff, 0xff, 0xff, 0x7f, 1, 2, 3, 4};
        ASSERT_TRUE(bad.SendFrame(junk));
        std::vector<uint8_t> none;
        ASSERT_TRUE(!bad.RecvFrame(none));
        ASSERT_EQ(Fetch(c, "pipe", 0, 0).messages.size(), static_cast<std::size_t>(10));
        broker.Stop();
    }
    CleanTestDir(dir);
}

TEST(broker_concurrent_offset_commits_share_file_writes) {
    const std::string dir = "test_data_commit_group";
    CleanTestDir(dir);
    mq::NetInit();
    {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = 0;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        const int port = broker.Port();
        const int kThreads = 6, kCommits = 30;
        std::vector<std::thread> threads;
        for (int t = 0; t < kThreads; ++t) {
            threads.emplace_back([&, t] {
                mq::TcpClient c;
                ASSERT_TRUE(c.Connect("127.0.0.1", port));
                for (int i = 1; i <= kCommits; ++i) {
                    mq::CommitOffsetRequest co;
                    co.header.api_key = mq::ApiKey::CommitOffset;
                    co.header.correlation_id = i;
                    co.group_id = "g" + std::to_string(t);
                    co.topic = "t";
                    co.offset = i * 10;
                    auto raw = RoundTrip(c, mq::SerializeCommitOffsetRequest(co));
                    mq::CommitOffsetResponse cr;
                    ASSERT_TRUE(mq::DeserializeCommitOffsetResponse(raw.data(), raw.size(), cr));
                    ASSERT_TRUE(cr.header.error == mq::ErrorCode::Ok);
                    ASSERT_EQ(cr.header.correlation_id, i);
                }
            });
        }
        for (auto& th : threads) th.join();
        auto st = broker.GetStats();
        std::printf("    %llu commits -> %llu offset-file writes\n",
                    static_cast<unsigned long long>(st.commit_requests),
                    static_cast<unsigned long long>(st.offset_file_writes));
        ASSERT_EQ(st.commit_requests, static_cast<uint64_t>(kThreads * kCommits));
        ASSERT_TRUE(st.offset_file_writes <= st.commit_requests);
        broker.Stop();
    }
    {
        mq::StateStore st(dir + "/offsets.dat");
        for (int t = 0; t < 6; ++t) ASSERT_EQ(st.LoadOffset("g" + std::to_string(t), "t", 0), 300);
    }
    CleanTestDir(dir);
}

// Names come from the network and end up in a path and in a '|'-separated file.
TEST(broker_names_from_clients_cannot_escape_or_break_the_data_dir) {
    const std::string root = "test_data_names";
    const std::string dir = root + "/data";
    CleanTestDir(root);
    const int port = 19398;
    mq::NetInit();
    auto with_broker = [&](auto&& body) {
        mq::BrokerConfig cfg;
        cfg.data_dir = dir;
        cfg.port = port;
        mq::Broker broker(cfg);
        ASSERT_TRUE(broker.Start());
        mq::TcpClient c;
        ASSERT_TRUE(c.Connect("127.0.0.1", port));
        body(c);
        c.Close();
        broker.Stop();
    };
    auto produce = [](mq::TcpClient& c, const std::string& topic, int partition) {
        mq::ProduceRequest req;
        req.header.api_key = mq::ApiKey::Produce;
        req.topic = topic;
        req.partition = partition;
        req.messages.push_back(MakeMsg("k", "v", topic));
        auto raw = RoundTrip(c, mq::SerializeProduceRequest(req));
        mq::ProduceResponse resp;
        ASSERT_TRUE(mq::DeserializeProduceResponse(raw.data(), raw.size(), resp));
        return resp.header.error;
    };
    auto fetch = [](mq::TcpClient& c, const std::string& topic) {
        mq::FetchRequest req;
        req.header.api_key = mq::ApiKey::Fetch;
        req.topic = topic;
        req.max_records = 1;
        auto raw = RoundTrip(c, mq::SerializeFetchRequest(req));
        mq::FetchResponse resp;
        ASSERT_TRUE(mq::DeserializeFetchResponse(raw.data(), raw.size(), resp));
        return resp.header.error;
    };
    auto commit = [](mq::TcpClient& c, const std::string& group, const std::string& topic) {
        mq::CommitOffsetRequest req;
        req.header.api_key = mq::ApiKey::CommitOffset;
        req.group_id = group;
        req.topic = topic;
        req.offset = 5;
        auto raw = RoundTrip(c, mq::SerializeCommitOffsetRequest(req));
        mq::CommitOffsetResponse resp;
        ASSERT_TRUE(mq::DeserializeCommitOffsetResponse(raw.data(), raw.size(), resp));
        return resp.header.error;
    };
    const auto ok = mq::ErrorCode::Ok;
    const auto invalid = mq::ErrorCode::InvalidRequest;

    with_broker([&](mq::TcpClient& c) {
        ASSERT_TRUE(commit(c, "team|ledger", "t") == ok);  // legal, and must survive a restart
        ASSERT_TRUE(produce(c, "Orders.v1_a-b", 0) == ok);
    });
    with_broker([&](mq::TcpClient& c) {
        for (const std::string topic : {"../escaped", "a/b", "a\\b", "c:x", "a|b", "a\nb", "", "..", "."}) {
            ASSERT_TRUE(produce(c, topic, 0) == invalid);
            ASSERT_TRUE(fetch(c, topic) == invalid);
            ASSERT_TRUE(commit(c, "g", topic) == invalid);
        }
        ASSERT_TRUE(produce(c, std::string(250, 'a'), 0) == invalid);
        ASSERT_TRUE(produce(c, "t", -1) == invalid);  // "t" + "-" + "-1" is also topic "t-", partition 1
        ASSERT_TRUE(commit(c, "g\ng|t|0|999", "t") == invalid);  // would add a line of its own
        ASSERT_TRUE(commit(c, "", "t") == invalid);
    });
    ASSERT_TRUE(!fs::exists(root + "/escaped-0"));
    mq::StateStore st(dir + "/offsets.dat");
    ASSERT_EQ(st.LoadOffset("team|ledger", "t", 0), 5);
    CleanTestDir(root);
}

// A file damaged by hand (or by an older broker) must not stop the broker.
TEST(state_store_skips_lines_it_cannot_parse) {
    const std::string dir = "test_data_bad_offsets";
    CleanTestDir(dir);
    fs::create_directories(dir);
    {
        std::ofstream out(dir + "/offsets.dat", std::ios::binary);
        out << "g|t|0|1\n" << "g|t|zero|1\n" << "g|t|1|99999999999999999999\n" << "no separators\n"
            << "|\n" << "g|t|2x|1\n" << "g|t|3|7\n";
    }
    mq::StateStore st(dir + "/offsets.dat");
    ASSERT_EQ(st.LoadOffset("g", "t", 0), 1);
    ASSERT_EQ(st.LoadOffset("g", "t", 1), -1);
    ASSERT_EQ(st.LoadOffset("g", "t", 2), -1);
    ASSERT_EQ(st.LoadOffset("g", "t", 3), 7);
    CleanTestDir(dir);
}

int main() {
    int tests_run = 0;
    int tests_passed = 0;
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
