#pragma once

#include <cstdint>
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
    /// where the log ended, even after rolling or retention. Unless the
    /// policy is Never, what was recovered is durable when this returns.
    PartitionLog(TopicName topic, PartitionId partition,
                 std::string base_dir = "data",
                 std::size_t segment_max_bytes = 64 * 1024 * 1024,
                 FsyncPolicy fsync_policy = FsyncPolicy::EveryAppend,
                 Disk& disk = Disk::Real());

    /// Append a message. Rolls segment if needed. Returns assigned offset.
    Offset Append(Message msg);

    /// Append every message under one lock so the batch gets contiguous
    /// offsets [base, base + n). Returns base, or -1 for an empty batch.
    /// Two producers on two connections can no longer interleave a batch.
    Offset AppendBatch(std::vector<Message>& msgs);

    /// Offset the next appended message will get (= high watermark).
    Offset NextOffset() const;

    /// Offsets below this are on stable storage, as far as recovery and
    /// Sync() know (with policy Never: simply written).
    Offset DurableEnd() const;

    /// Fetch messages starting from `start`, up to `max_records`, and only
    /// offsets below `end` (the broker passes its visibility watermark so a
    /// consumer never reads a record that is not durable yet).
    /// Reads across segment boundaries if needed.
    std::vector<Message> Fetch(Offset start, std::size_t max_records,
                               Offset end = INT64_MAX) const;

    /// Result of Sync(): `durable_end` = every offset below it is on stable
    /// storage (or, with policy Never, simply written).
    struct SyncResult {
        bool ok = true;
        Offset durable_end = 0;
    };

    /// Group commit: make everything appended so far durable with ONE fsync,
    /// however many appends (from however many producers) it covers.
    /// Safe to call from a thread other than the one appending: the fsync
    /// runs outside the partition lock, so appends continue meanwhile.
    SyncResult Sync();

    /// Number of fsyncs Sync() issued (tests, metrics).
    std::size_t SyncCalls() const {
        std::lock_guard<std::mutex> lock(mu_);
        return sync_calls_;
    }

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
    bool RollSegment();
    std::string SegmentFilePath(Offset base_offset) const;
    bool LoadExistingSegments();

    TopicName topic_;
    PartitionId partition_;
    std::string dir_path_;
    std::size_t segment_max_bytes_;
    FsyncPolicy fsync_policy_;
    Disk& disk_;
    std::vector<std::unique_ptr<Segment>> segments_;
    Offset synced_end_ = 0;      // offsets below this are known durable
    std::size_t sync_calls_ = 0;
    bool failed_ = false;        // an fsync failed: refuse further appends

    // The broker serves each connection on its own thread, so Append (writer)
    // and Fetch (readers) of one partition run concurrently. One mutex per
    // partition: partitions stay independent, a partition is serialized.
    mutable std::mutex mu_;
};

}  // namespace mq
