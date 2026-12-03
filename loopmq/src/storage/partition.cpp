#include "storage/partition.hpp"

#include <algorithm>
#include <filesystem>
#include <chrono>
#include <cstdio>
#include <iomanip>
#include <sstream>

#include "common/logger.hpp"

// Platform-specific directory creation
#ifdef _WIN32
#include <direct.h>
#define MKDIR(path) _mkdir(path)
#else
#include <sys/stat.h>
#define MKDIR(path) mkdir(path, 0755)
#endif

namespace mq {

namespace {

void MakeDirRecursive(const std::string& path) {
    std::string current;
    for (std::size_t i = 0; i < path.size(); ++i) {
        current += path[i];
        if (path[i] == '/' || path[i] == '\\' || i == path.size() - 1) {
            MKDIR(current.c_str());
        }
    }
}

}  // anonymous namespace

PartitionLog::PartitionLog(TopicName topic, PartitionId partition,
                           std::string base_dir,
                           std::size_t segment_max_bytes,
                           FsyncPolicy fsync_policy)
    : topic_(std::move(topic)),
      partition_(partition),
      segment_max_bytes_(segment_max_bytes),
      fsync_policy_(fsync_policy) {
    // Build directory: data/{topic}-{partition}/
    dir_path_ = base_dir + "/" + topic_ + "-" + std::to_string(partition_);
    EnsureDir();
    LoadExistingSegments();

    if (segments_.empty()) {
        // Create the first segment
        segments_.push_back(
            std::make_unique<Segment>(SegmentFilePath(0), 0, fsync_policy_));
        MQ_LOG_INFO("Created initial segment for %s-%d",
                    topic_.c_str(), partition_);
    }
    // What recovery found on disk counts as durable.
    synced_end_ = segments_.back()->NextOffset();
}

void PartitionLog::EnsureDir() {
    MakeDirRecursive(dir_path_);
}

std::string PartitionLog::SegmentFilePath(Offset base_offset) const {
    // Format: 00000000000000000000.log (20 digits, zero-padded)
    std::ostringstream oss;
    oss << dir_path_ << "/"
        << std::setfill('0') << std::setw(20) << base_offset << ".log";
    return oss.str();
}

void PartitionLog::LoadExistingSegments() {
    // Every segment is named by its base offset: 20 digits + ".log".
    // Load all of them in offset order; segment 0 may already be gone
    // because of retention.
    namespace fs = std::filesystem;
    std::vector<Offset> bases;
    std::error_code ec;
    for (const auto& entry : fs::directory_iterator(dir_path_, ec)) {
        if (!entry.is_regular_file()) continue;
        const std::string name = entry.path().filename().string();
        if (name.size() != 24 || name.substr(20) != ".log") continue;
        const std::string digits = name.substr(0, 20);
        if (!std::all_of(digits.begin(), digits.end(),
                         [](char c) { return c >= '0' && c <= '9'; })) {
            continue;
        }
        bases.push_back(static_cast<Offset>(std::stoll(digits)));
    }
    if (ec) {
        MQ_LOG_ERROR("Cannot list %s: %s", dir_path_.c_str(),
                     ec.message().c_str());
        return;
    }
    std::sort(bases.begin(), bases.end());

    for (Offset base : bases) {
        auto seg = std::make_unique<Segment>(SegmentFilePath(base), base,
                                             fsync_policy_);
        if (!segments_.empty() &&
            segments_.back()->NextOffset() != seg->BaseOffset()) {
            MQ_LOG_WARN("Offset gap in %s-%d: segment ends at %lld, next starts at %lld",
                        topic_.c_str(), partition_,
                        static_cast<long long>(segments_.back()->NextOffset()),
                        static_cast<long long>(seg->BaseOffset()));
        }
        segments_.push_back(std::move(seg));
    }

    if (!segments_.empty()) {
        MQ_LOG_INFO("Loaded %zu segment(s) for %s-%d, next_offset=%lld",
                    segments_.size(), topic_.c_str(), partition_,
                    static_cast<long long>(segments_.back()->NextOffset()));
    }
}

Offset PartitionLog::Append(Message msg) {
    std::lock_guard<std::mutex> lock(mu_);
    return AppendLocked(std::move(msg));
}

Offset PartitionLog::AppendBatch(std::vector<Message>& msgs) {
    std::lock_guard<std::mutex> lock(mu_);
    Offset base = -1;
    for (auto& m : msgs) {
        Offset off = AppendLocked(std::move(m));
        if (off < 0) return -1;  // I/O error: the producer gets an error, may retry
        if (base < 0) base = off;
    }
    return base;
}

Offset PartitionLog::NextOffset() const {
    std::lock_guard<std::mutex> lock(mu_);
    return segments_.empty() ? 0 : segments_.back()->NextOffset();
}

Offset PartitionLog::AppendLocked(Message msg) {
    if (failed_) return -1;
    msg.topic = topic_;
    msg.partition = partition_;

    // Check if we need to roll to a new segment
    Segment* active = segments_.back().get();
    if (active->FileSize() >= segment_max_bytes_) {
        RollSegment();
        active = segments_.back().get();
    }

    return active->Append(msg);
}

void PartitionLog::RollSegment() {
    Segment* old = segments_.back().get();
    Offset new_base = old->NextOffset();
    old->Close();

    MQ_LOG_INFO("Rolling segment for %s-%d: new base_offset=%lld",
                topic_.c_str(), partition_,
                static_cast<long long>(new_base));

    segments_.push_back(
        std::make_unique<Segment>(SegmentFilePath(new_base), new_base,
                                  fsync_policy_));
}

PartitionLog::SyncResult PartitionLog::Sync() {
    std::shared_ptr<SyncHandle> handle;
    Offset target = 0;
    {
        std::lock_guard<std::mutex> lock(mu_);
        if (failed_) return {false, synced_end_};
        target = segments_.back()->NextOffset();
        if (target <= synced_end_) return {true, synced_end_};
        // Every byte of offsets < target has been write()n to the OS already
        // (Segment::Append flushes the stream before bumping NextOffset), so
        // one fsync of this handle covers all of them. Segments rolled since
        // the last Sync were fsynced by Segment::Close during the roll.
        handle = segments_.back()->SyncRef();
    }

    // The slow part, WITHOUT the lock: producers keep appending meanwhile
    // and their records will ride the next fsync (natural group commit).
    const bool ok = handle == nullptr || handle->Sync();

    std::lock_guard<std::mutex> lock(mu_);
    if (!ok) {
        // fsync failure is not retryable (the kernel may have dropped the
        // dirty pages and cleared the error): this partition stops for good.
        MQ_LOG_ERROR("fsync failed for %s-%d; partition is now read-only",
                     topic_.c_str(), partition_);
        failed_ = true;
        segments_.back()->MarkIoFailed();
        return {false, synced_end_};
    }
    if (handle) ++sync_calls_;
    if (target > synced_end_) synced_end_ = target;
    return {true, synced_end_};
}

std::vector<Message> PartitionLog::Fetch(Offset start,
                                          std::size_t max_records,
                                          Offset end) const {
    std::lock_guard<std::mutex> lock(mu_);
    std::vector<Message> result;
    if (segments_.empty() || start >= end) return result;
    // Offsets are dense, so [start, end) holds at most end - start records.
    if (static_cast<uint64_t>(end - start) < max_records) {
        max_records = static_cast<std::size_t>(end - start);
    }

    // Find the segment that contains `start`
    // Segments are ordered by base_offset. Find the last segment whose
    // base_offset <= start.
    std::size_t seg_idx = 0;
    for (std::size_t i = 0; i < segments_.size(); ++i) {
        if (segments_[i]->BaseOffset() <= start) {
            seg_idx = i;
        } else {
            break;
        }
    }

    // Read across segments
    std::size_t remaining = max_records;
    for (std::size_t i = seg_idx; i < segments_.size() && remaining > 0; ++i) {
        Offset read_from = (i == seg_idx) ? start : segments_[i]->BaseOffset();
        auto msgs = segments_[i]->ReadFrom(read_from, remaining);
        remaining -= msgs.size();
        for (auto& m : msgs) {
            if (m.offset >= end) return result;
            result.push_back(std::move(m));
        }
    }

    return result;
}

int PartitionLog::CleanExpiredSegments(TimestampMs retention_ms) {
    std::lock_guard<std::mutex> lock(mu_);
    if (segments_.size() <= 1) return 0;  // Keep at least the active segment

    auto now_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                      std::chrono::system_clock::now().time_since_epoch())
                      .count();

    int removed = 0;
    // Never remove the last (active) segment
    auto it = segments_.begin();
    while (it != segments_.end() && segments_.size() > 1) {
        if ((*it)->LastTimestamp() > 0 &&
            now_ms - (*it)->LastTimestamp() > retention_ms) {
            MQ_LOG_INFO("Removing expired segment: base_offset=%lld, age=%lld ms",
                        static_cast<long long>((*it)->BaseOffset()),
                        static_cast<long long>(now_ms - (*it)->LastTimestamp()));
            (*it)->Remove();
            it = segments_.erase(it);
            ++removed;
        } else {
            ++it;
        }
    }

    return removed;
}

}  // namespace mq
