#pragma once

#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "common/config.hpp"
#include "common/types.hpp"
#include "storage/segment.hpp"

namespace mq {

/// PartitionLog manages a sequence of WAL Segments for one (topic, partition).
/// When the active segment exceeds segment_max_bytes, a new segment is created.
/// Supports retention-based cleanup of old segments.
class PartitionLog {
  public:
    /// @param topic       Topic name
    /// @param partition   Partition id
    /// @param base_dir    Base data directory (e.g., "data")
    /// @param segment_max_bytes  Max size per segment before rolling
    /// @param fsync_policy       Durability policy passed to every segment
    ///
    /// On construction every `<base_offset>.log` file in the partition
    /// directory is loaded in offset order, so a restart continues exactly
    /// where the log ended, even after rolling or retention.
    PartitionLog(TopicName topic, PartitionId partition,
                 std::string base_dir = "data",
                 std::size_t segment_max_bytes = 64 * 1024 * 1024,
                 FsyncPolicy fsync_policy = FsyncPolicy::EveryAppend);

    /// Append a message. Rolls segment if needed. Returns assigned offset.
    Offset Append(Message msg);

    /// Append every message under one lock so the batch gets contiguous
    /// offsets [base, base + n). Returns base, or -1 for an empty batch.
    /// Two producers on two connections can no longer interleave a batch.
    Offset AppendBatch(std::vector<Message>& msgs);

    /// Offset the next appended message will get (= high watermark).
    Offset NextOffset() const;

    /// Fetch messages starting from `start`, up to `max_records`.
    /// Reads across segment boundaries if needed.
    std::vector<Message> Fetch(Offset start, std::size_t max_records) const;

    /// Remove segments older than retention_ms milliseconds.
    /// Returns number of segments removed.
    int CleanExpiredSegments(TimestampMs retention_ms);

    /// Get the directory path for this partition's data.
    const std::string& DirPath() const { return dir_path_; }

    /// Total number of segments.
    std::size_t SegmentCount() const {
        std::lock_guard<std::mutex> lock(mu_);
        return segments_.size();
    }

  private:
    Offset AppendLocked(Message msg);
    void EnsureDir();
    void RollSegment();
    std::string SegmentFilePath(Offset base_offset) const;
    void LoadExistingSegments();

    TopicName topic_;
    PartitionId partition_;
    std::string dir_path_;
    std::size_t segment_max_bytes_;
    FsyncPolicy fsync_policy_;
    std::vector<std::unique_ptr<Segment>> segments_;

    // The broker serves each connection on its own thread, so Append (writer)
    // and Fetch (readers) of one partition run concurrently. One mutex per
    // partition: partitions stay independent, a partition is serialized.
    mutable std::mutex mu_;
};

}  // namespace mq
