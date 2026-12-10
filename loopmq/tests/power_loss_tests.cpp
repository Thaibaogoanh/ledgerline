/// Power-loss tests: run the partition log and the offsets file on a simulated
/// disk, cut the power after EVERY disk operation, reopen what is left, check:
///  - a record that was durable (ACKed, or visible to consumers) is still
///    there with the same offset and content, unless retention removed it;
///  - offsets have no holes, before and after;
///  - a committed consumer offset never goes back, and never jumps past what
///    a consumer asked to commit.

#include <map>
#include <chrono>
#include <memory>
#include <set>
#include <string>
#include <thread>
#include <vector>

#include "message/serialization.hpp"
#include "sim_disk.hpp"
#include "storage/partition.hpp"
#include "storage/state_store.hpp"
#include "test_framework.hpp"

namespace {

using mq::Offset;

constexpr std::size_t kSegmentBytes = 1500;
constexpr std::size_t kAll = 1u << 30;
const char* const kOffsetsFile = "sim/offsets.dat";
std::size_t g_states = 0;

#define CHECK_AT(cond)                                                              \
    do {                                                                            \
        if (!(cond)) {                                                              \
            std::fprintf(stderr, "  %s:%d: %s\n    %s\n", __FILE__, __LINE__, #cond, \
                         where.c_str());                                            \
            std::abort();                                                           \
        }                                                                           \
    } while (0)

mq::Message Msg(const std::string& value, bool expired) {
    mq::Message m;
    m.value.assign(value.begin(), value.end());
    // Far in the future or long ago: retention must not depend on the clock here.
    m.timestamp_ms = expired ? 1 : 4102444800000LL;
    return m;
}

std::string Value(const mq::Message& m) { return {m.value.begin(), m.value.end()}; }

/// Holds from the moment `at` disk operations were done.
struct Fact {
    std::size_t at;
    Offset value;
};

Offset MaxAt(const std::vector<Fact>& facts, std::size_t cut, Offset none) {
    for (const Fact& f : facts) {
        if (f.at <= cut) none = std::max(none, f.value);
    }
    return none;
}

std::unique_ptr<mq::PartitionLog> OpenLog(SimDisk& disk, mq::FsyncPolicy policy) {
    return std::make_unique<mq::PartitionLog>("t", 0, "sim", kSegmentBytes, policy, disk);
}

struct World {
    explicit World(mq::FsyncPolicy p) : policy(p) { Open(); }

    mq::FsyncPolicy policy;
    SimDisk disk;
    std::unique_ptr<mq::PartitionLog> log;
    std::unique_ptr<mq::StateStore> offsets;

    // What may be stored at an offset. A failed append can still have reached
    // the disk (its fsync failed); a successful one settles the question.
    std::map<Offset, std::set<std::string>> values;
    std::vector<Fact> durable;    // offsets below this must survive
    std::vector<Fact> removed;    // offsets below this may be gone (retention)
    std::vector<Fact> committed;  // consumer offset that was acknowledged
    std::vector<Fact> requested;  // consumer offset somebody asked for
    Offset appended_end = 0;      // after the last append that succeeded
    Offset last_request = 0;

    void Open() {
        log.reset();
        offsets.reset();
        log = OpenLog(disk, policy);
        offsets = std::make_unique<mq::StateStore>(kOffsetsFile, disk);
        durable.push_back({disk.Operations(), log->DurableEnd()});
        committed.push_back({disk.Operations(), offsets->LoadOffset("g", "t", 0)});
    }
    bool Append(const std::string& v, bool expired = false) {
        values[log->NextOffset()].insert(v);
        const Offset off = log->Append(Msg(v, expired));
        if (off < 0) return false;
        ASSERT_EQ(values[off].count(v), static_cast<std::size_t>(1));
        values[off] = {v};
        appended_end = off + 1;
        if (policy == mq::FsyncPolicy::EveryAppend) durable.push_back({disk.Operations(), off + 1});
        return true;
    }
    bool Sync() {
        const auto r = log->Sync();
        if (r.ok) durable.push_back({disk.Operations(), r.durable_end});
        return r.ok;
    }
    bool Commit() {
        requested.push_back({disk.Operations(), ++last_request});
        if (!offsets->SaveOffset("g", "t", 0, last_request)) return false;
        committed.push_back({disk.Operations(), last_request});
        return true;
    }
    void Retention() {
        const std::size_t at = disk.Operations();
        try {
            log->CleanExpiredSegments(0);
        } catch (const Killed&) {
            removed.push_back({at, log->NextOffset()});
            throw;
        }
        const auto rest = log->Fetch(0, 1);
        removed.push_back({at, rest.empty() ? log->NextOffset() : rest[0].offset});
    }
};

/// Dense offsets, right contents, everything recovered is durable.
void CheckLog(const World& w, const mq::PartitionLog& log, Offset durable_end, Offset removed_end,
              const std::string& where) {
    CHECK_AT(log.NextOffset() >= durable_end);
    CHECK_AT(log.DurableEnd() == log.NextOffset());
    const auto msgs = log.Fetch(0, kAll);
    Offset expect = msgs.empty() ? log.NextOffset() : msgs[0].offset;
    CHECK_AT(expect <= removed_end);
    for (const auto& m : msgs) {
        CHECK_AT(m.offset == expect);
        const auto it = w.values.find(m.offset);
        CHECK_AT(it != w.values.end() && it->second.count(Value(m)) == 1);
        ++expect;
    }
    CHECK_AT(expect == log.NextOffset());
}

void CheckImage(const World& w, std::size_t cut, SimDisk& image, const std::string& where) {
    ++g_states;
    const auto log = OpenLog(image, w.policy);
    CheckLog(w, *log, MaxAt(w.durable, cut, 0), MaxAt(w.removed, cut, 0), where);
    const Offset off = mq::StateStore(kOffsetsFile, image).LoadOffset("g", "t", 0);
    CHECK_AT(off >= MaxAt(w.committed, cut, -1));
    CHECK_AT(off <= MaxAt(w.requested, cut, -1));
}

void CutEverywhere(const World& w, int random_images, unsigned seed) {
    std::mt19937 rng(seed);
    for (std::size_t cut = 0; cut <= w.disk.Operations(); ++cut) {
        for (const Loss loss : {Loss::AllLost, Loss::AllKept, Loss::SizesWithoutData, Loss::Random}) {
            for (int i = 0; i < (loss == Loss::Random ? random_images : 1); ++i) {
                const std::string where = "seed " + std::to_string(seed) + ", cut " + std::to_string(cut) +
                                          ", loss " + std::to_string(static_cast<int>(loss)) + " #" +
                                          std::to_string(i);
                auto image = w.disk.AfterPowerCut(cut, loss, rng);
                CheckImage(w, cut, *image, where);
                // Power fails again during or right after that recovery.
                const std::size_t second = rng() % (image->Operations() + 1);
                auto again = image->AfterPowerCut(second, loss, rng);
                CheckImage(w, cut, *again, where + ", again after " + std::to_string(second));
            }
        }
    }
}

/// The simulated faults are logged as errors by design: keep them off the
/// screen (and restore the level the other tests use).
struct Quiet {
    Quiet() { mq::Logger::Instance().SetLevel(static_cast<mq::LogLevel>(4)); }
    ~Quiet() { mq::Logger::Instance().SetLevel(mq::LogLevel::Warn); }
};

void RandomWorkloads(mq::FsyncPolicy policy) {
    Quiet quiet;
    int kills = 0, failures = 0, rolls = 0, removals = 0, overlaps = 0;
    g_states = 0;
    for (unsigned seed = 1; seed <= 30; ++seed) {
        std::mt19937 rng(seed);
        World w(policy);
        for (int step = 0; step < 50; ++step) {
            if (rng() % 10 == 0) w.disk.kill_in = static_cast<int>(rng() % 8);
            if (rng() % 12 == 0) {
                switch (rng() % 4) {
                    case 0: w.disk.fail_truncate = true; [[fallthrough]];
                    case 1: w.disk.fail_write_after = static_cast<int>(rng() % 100); break;
                    default: w.disk.fail_sync = true;
                }
            }
            const std::string v = "v" + std::to_string(seed) + "-" + std::to_string(step) +
                                  std::string(rng() % 4 * 200, 'x');
            const std::size_t segments = w.log->SegmentCount();
            try {
                bool ok = true;
                switch (rng() % 9) {
                    case 0: case 1: case 2: case 3: ok = w.Append(v, rng() % 2 == 0); break;
                    case 4: case 5:
                        // A producer appends while the fsync is running. (Not
                        // when that append would fsync too, by policy or to
                        // roll: it would wait for the running fsync, which
                        // waits for it here.)
                        if (policy == mq::FsyncPolicy::OnFlush && rng() % 2 == 0) {
                            w.disk.during_sync = [&](std::size_t size) {
                                if (size >= kSegmentBytes || w.disk.kill_in >= 0) return;
                                std::thread([&] { overlaps += w.Append(v + "during") ? 1 : 0; }).join();
                            };
                        }
                        ok = w.Sync();
                        w.disk.during_sync = nullptr;
                        break;
                    case 6: case 7: ok = w.Commit(); break;
                    default: w.Retention();
                }
                if (w.log->SegmentCount() > segments) ++rolls;
                if (w.log->SegmentCount() < segments) ++removals;
                if (ok) continue;
                // A failed fsync stops the partition until the broker restarts.
                ++failures;
                if (rng() % 2 == 0) continue;
            } catch (const Killed&) {
                ++kills;
            }
            w.disk.kill_in = w.disk.fail_write_after = -1;
            w.disk.fail_truncate = w.disk.fail_sync = false;
            w.disk.during_sync = nullptr;
            w.Open();
            // A restart alone loses nothing that was appended.
            CheckLog(w, *w.log, w.appended_end, MaxAt(w.removed, w.disk.Operations(), 0),
                     "restart, seed " + std::to_string(seed));
        }
        CutEverywhere(w, 4, seed);
    }
    std::printf("    %zu disk states; %d kills, %d failures, %d rolls, %d removals, %d appends during fsync\n",
                g_states, kills, failures, rolls, removals, overlaps);
    // Guard against a workload that silently stopped exercising something.
    ASSERT_TRUE(kills > 30 && failures > 30 && rolls > 30 && removals > 10);
    ASSERT_TRUE(policy == mq::FsyncPolicy::EveryAppend || overlaps > 10);
}

}  // namespace

TEST(power_loss_random_workloads_group_commit) { RandomWorkloads(mq::FsyncPolicy::OnFlush); }

TEST(power_loss_random_workloads_fsync_every_append) { RandomWorkloads(mq::FsyncPolicy::EveryAppend); }

TEST(power_loss_after_restart_on_page_cache_only_records) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(w.Append("only in the page cache"));
    w.Open();  // kill -9 before the fsync; the record is readable, so consumers get it
    ASSERT_EQ(w.log->DurableEnd(), 1);
    CutEverywhere(w, 4, 1);
}

TEST(power_loss_after_restart_on_failed_fsync) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(w.Append("a"));
    w.disk.fail_sync = true;
    ASSERT_TRUE(!w.Sync());
    ASSERT_TRUE(!w.Sync());      // never "succeeds" on retry
    ASSERT_TRUE(!w.Append("b"));
    w.Open();
    ASSERT_EQ(w.log->DurableEnd(), 1);
    CutEverywhere(w, 4, 2);
}

TEST(power_loss_failed_fsync_during_roll_is_not_acknowledged) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    while (w.log->SegmentCount() == 1) {
        w.disk.fail_sync = true;  // the only fsync from here on is the roll's
        if (!w.Append(std::string(400, 'r'))) break;
    }
    ASSERT_EQ(w.log->SegmentCount(), static_cast<std::size_t>(1));
    ASSERT_TRUE(!w.Sync());
    w.Open();
    CutEverywhere(w, 4, 3);
}

// The event loop rolls the segment while the storage thread's fsync of it is
// running and about to fail. The roll's own fsync would "succeed" (the kernel
// dropped the pages), and recovery trusts every segment but the last.
TEST(power_loss_roll_during_a_failing_fsync) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(w.Append(std::string(kSegmentBytes, 'a')));  // the next append rolls
    std::thread producer;
    Offset rolled = 0;
    w.disk.fail_sync = true;
    w.disk.during_sync = [&](std::size_t) {
        producer = std::thread([&] { rolled = w.log->Append(Msg("b", false)); });
        // Long enough to reach the roll's fsync. If not, the append finds the
        // partition already stopped and fails too.
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
    };
    const bool synced = w.Sync();
    producer.join();
    ASSERT_TRUE(!synced);
    ASSERT_EQ(rolled, -1);
    ASSERT_EQ(w.log->SegmentCount(), static_cast<std::size_t>(1));
    w.Open();
    CutEverywhere(w, 4, 5);
}

TEST(disk_full_is_temporary_and_leaves_no_phantom_record) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(w.Append("first"));

    // A producer's value that contains a complete loopmq record for offset 2,
    // placed exactly where a short record at offset 1 ends.
    mq::Message phantom = Msg("phantom", false);
    phantom.topic = "t";
    phantom.offset = 2;
    const auto inner = mq::Serialize(phantom);
    mq::Message small = Msg("short", false);
    small.topic = "t";
    small.offset = 1;
    const std::size_t value_at = 4 + 4 + 4 + 4;  // total_size, crc, key_len, value_len
    std::string evil(mq::Serialize(small).size() - value_at, 'p');
    evil.append(inner.begin(), inner.end());

    w.disk.fail_write_after = static_cast<int>(value_at + evil.size());
    ASSERT_TRUE(!w.Append(evil));
    ASSERT_TRUE(w.Append("short"));  // space is back: no restart needed
    ASSERT_TRUE(w.Sync());
    w.Open();
    ASSERT_EQ(w.log->NextOffset(), 2);
    CutEverywhere(w, 4, 4);

    // The same, but the half record cannot be cut off: no more writes.
    World u(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(u.Append("first"));
    u.disk.fail_write_after = static_cast<int>(value_at + evil.size());
    u.disk.fail_truncate = true;
    ASSERT_TRUE(!u.Append(evil));
    ASSERT_TRUE(!u.Append("short"));
    u.Open();
    ASSERT_EQ(u.log->NextOffset(), 1);
    ASSERT_TRUE(u.Append("short"));
}

TEST(recovery_stops_at_a_record_that_is_not_the_next_offset) {
    Quiet quiet;
    World w(mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(w.Append("first"));
    auto file = w.disk.Open("sim/t-0/00000000000000000000.log", false);
    mq::Message stray = Msg("stray", false);
    stray.topic = "t";
    stray.offset = 7;
    const auto bytes = mq::Serialize(stray);
    ASSERT_TRUE(file->WriteAt(file->Size(), bytes.data(), bytes.size()));
    w.Open();
    ASSERT_EQ(w.log->NextOffset(), 1);
}

TEST(recovery_does_not_allocate_what_a_torn_size_field_says) {
    Quiet quiet;
    SimDisk disk;
    OpenLog(disk, mq::FsyncPolicy::OnFlush);
    const uint8_t garbage[8] = {0xFF, 0xFF, 0xFF, 0xFF, 1, 2, 3, 4};  // "a 4 GiB record"
    ASSERT_TRUE(disk.Open("sim/t-0/00000000000000000000.log", false)->WriteAt(0, garbage, 8));
    const auto log = OpenLog(disk, mq::FsyncPolicy::OnFlush);
    ASSERT_TRUE(disk.largest_read < 1024);
    ASSERT_EQ(log->NextOffset(), 0);
    ASSERT_EQ(log->Append(Msg("ok", false)), 0);
}
