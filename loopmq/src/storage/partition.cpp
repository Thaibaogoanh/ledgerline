#include "storage/partition.hpp"

#include <algorithm>
#include <chrono>
#include <iomanip>
#include <sstream>

#include "common/logger.hpp"

namespace mq {

PartitionLog::PartitionLog(TopicName topic, PartitionId partition,
                           std::string base_dir,
                           std::size_t segment_max_bytes,
                           FsyncPolicy fsync_policy, Disk& disk)
    : topic_(std::move(topic)),
      partition_(partition),
      segment_max_bytes_(segment_max_bytes),
      fsync_policy_(fsync_policy),
      disk_(disk) {
    // Build directory: data/{topic}-{partition}/
    dir_path_ = base_dir + "/" + topic_ + "-" + std::to_string(partition_);
    if (!disk_.CreateDirs(dir_path_) || !LoadExistingSegments()) {
        MQ_LOG_ERROR("Cannot open the data directory of %s-%d", topic_.c_str(), partition_);
        failed_ = true;
    }
    if (segments_.empty()) {
        // Create the first segment
        segments_.push_back(std::make_unique<Segment>(SegmentFilePath(0), 0, fsync_policy_, disk_));
    }
    // Reading a record back does not prove it is on the device: after a kill
    // it may exist only in the page cache. Only the last segment can hold such
    // records, because a roll fsyncs the old segment first.
    if (!failed_ && !segments_.back()->PrepareAppend()) failed_ = true;
    synced_end_ = failed_ ? segments_.back()->BaseOffset() : segments_.back()->NextOffset();
}

std::string PartitionLog::SegmentFilePath(Offset base_offset) const {
    // Format: 00000000000000000000.log (20 digits, zero-padded)
    std::ostringstream oss;
    oss << dir_path_ << "/"
        << std::setfill('0') << std::setw(20) << base_offset << ".log";
    return oss.str();
}

bool PartitionLog::LoadExistingSegments() {
    // Every segment is named by its base offset: 20 digits + ".log".
    // Load all of them in offset order; segment 0 may already be gone
    // because of retention.
    std::vector<std::string> names;
    if (!disk_.List(dir_path_, names)) return false;
    std::vector<Offset> bases;
    for (const auto& name : names) {
        if (name.size() != 24 || name.substr(20) != ".log") continue;
        const std::string digits = name.substr(0, 20);
        if (!std::all_of(digits.begin(), digits.end(),
                         [](char c) { return c >= '0' && c <= '9'; })) {
            continue;
        }
        bases.push_back(static_cast<Offset>(std::stoll(digits)));
    }
    std::sort(bases.begin(), bases.end());

    for (Offset base : bases) {
        auto seg = std::make_unique<Segment>(SegmentFilePath(base), base,
                                             fsync_policy_, disk_);
        if (!segments_.empty() &&
            segments_.back()->NextOffset() != seg->BaseOffset()) {
            MQ_LOG_WARN("Offset gap in %s-%d: segment ends at %lld, next starts at %lld",
                        topic_.c_str(), partition_,
                        static_cast<long long>(segments_.back()->NextOffset()),
                        static_cast<long long>(seg->BaseOffset()));
        }
        if (!segments_.empty()) segments_.back()->Close();  // sealed: reads reopen it
        segments_.push_back(std::move(seg));
    }

    if (!segments_.empty()) {
        MQ_LOG_INFO("Loaded %zu segment(s) for %s-%d, next_offset=%lld",
                    segments_.size(), topic_.c_str(), partition_,
                    static_cast<long long>(segments_.back()->NextOffset()));
    }
    return true;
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

Offset PartitionLog::DurableEnd() const {
    std::lock_guard<std::mutex> lock(mu_);
    return synced_end_;
}

Offset PartitionLog::AppendLocked(Message msg) {
    if (failed_) return -1;
    msg.topic = topic_;
    msg.partition = partition_;

    // Check if we need to roll to a new segment
    Segment* active = segments_.back().get();
    if (active->FileSize() >= segment_max_bytes_) {
        if (!RollSegment()) return -1;
        active = segments_.back().get();
    }

    return active->Append(msg);
}

bool PartitionLog::RollSegment() {
    Segment* old = segments_.back().get();
    const Offset new_base = old->NextOffset();
    MQ_LOG_INFO("Rolling segment for %s-%d: new base_offset=%lld",
                topic_.c_str(), partition_,
                static_cast<long long>(new_base));

    // Sync() and recovery both rely on every segment but the last being
    // durable, so a new one must not exist before the old one is.
    if (!old->Flush()) {
        failed_ = true;
        return false;
    }
    auto next = std::make_unique<Segment>(SegmentFilePath(new_base), new_base,
                                          fsync_policy_, disk_);
    if (!next->PrepareAppend()) return false;  // the next append tries again
    old->Close();
    segments_.push_back(std::move(next));
    return true;
}

PartitionLog::SyncResult PartitionLog::Sync() {
    std::shared_ptr<DiskFile> file;
    Offset target = 0;
    {
        std::lock_guard<std::mutex> lock(mu_);
        if (failed_) return {false, synced_end_};
        target = segments_.back()->NextOffset();
        if (target <= synced_end_) return {true, synced_end_};
        if (fsync_policy_ == FsyncPolicy::Never) {
            synced_end_ = target;
            return {true, synced_end_};
        }
        // Every byte of offsets < target has been write()n to the OS already
        // (Segment::Append writes before bumping NextOffset), so one fsync of
        // this file covers all of them. Segments rolled since the last Sync
        // were fsynced by the roll.
        file = segments_.back()->SyncRef();
    }

    // The slow part, WITHOUT the lock: producers keep appending meanwhile
    // and their records will ride the next fsync (natural group commit).
    const bool ok = file != nullptr && file->Sync();

    std::lock_guard<std::mutex> lock(mu_);
    if (!ok) {
        // fsync failure is not retryable (the kernel may have dropped the
        // dirty pages and cleared the error): this partition stops for good.
        MQ_LOG_ERROR("fsync failed for %s-%d; partition is now read-only",
                     topic_.c_str(), partition_);
        failed_ = true;
        return {false, synced_end_};
    }
    ++sync_calls_;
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
            // One directory fsync per file, oldest first: if the power fails,
            // what is left must still be one contiguous range of offsets.
            if (!(*it)->Remove()) break;
            it = segments_.erase(it);
            ++removed;
            if (!disk_.SyncDir(dir_path_)) break;
        } else {
            // Timestamps come from producers, so a later segment can look
            // older than this one. Removing it would punch a hole in the log.
            break;
        }
    }

    return removed;
}

}  // namespace mq
