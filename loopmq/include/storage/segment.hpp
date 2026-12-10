#pragma once

#include <map>
#include <memory>
#include <string>
#include <vector>

#include "common/types.hpp"
#include "message/message.hpp"
#include "storage/disk.hpp"

namespace mq {

/// A Segment is a single WAL (Write-Ahead Log) file on disk.
/// Records are appended sequentially and can be read back by offset.
/// The segment maintains an in-memory index: offset → file position.
class Segment {
  public:
    /// @param filepath  Path to the segment file (e.g., "data/topic-0/00000000.log")
    /// @param base_offset  The offset of the first record in this segment
    /// @param fsync_policy When appended bytes are forced to stable storage
    ///
    /// Opening an existing file only reads it: the index is rebuilt up to the
    /// first truncated or corrupt record (a torn write from a crash). Nothing
    /// is modified or created before PrepareAppend().
    Segment(std::string filepath, Offset base_offset,
            FsyncPolicy fsync_policy = FsyncPolicy::EveryAppend,
            Disk& disk = Disk::Real());

    Segment(const Segment&) = delete;
    Segment& operator=(const Segment&) = delete;

    /// Make the segment ready for appends: create the file if needed, cut off
    /// a torn tail and, unless the policy is Never, make what recovery read
    /// (and the file's name) durable. Append() calls it on first use.
    bool PrepareAppend();

    /// Append a message to the segment. Returns the assigned offset, or -1 on
    /// I/O error. After a failed write the segment is as before the call;
    /// after a failed fsync it refuses further writes.
    Offset Append(const Message& msg);

    /// Read messages starting from `start` offset, up to `max_records`.
    std::vector<Message> ReadFrom(Offset start, std::size_t max_records) const;

    Offset BaseOffset() const { return base_offset_; }
    Offset NextOffset() const { return next_offset_; }

    /// Bytes of valid records. Smaller than the on-disk size only while a
    /// torn tail found during recovery has not been truncated yet.
    std::size_t FileSize() const { return file_size_; }

    /// fsync what was appended, unless the policy is Never. False on I/O error.
    bool Flush();

    /// Number of successful fsyncs of appended records (tests, metrics).
    std::size_t SyncCount() const { return sync_count_; }

    /// The file, to fsync it from another thread outside the partition lock.
    /// Shared: the descriptor stays open until the last owner lets go, so its
    /// number cannot be reused for another file under a running fsync.
    std::shared_ptr<DiskFile> SyncRef() const { return file_; }

    /// Flush and release the file. Reads open it again. False if the flush
    /// failed: the records are then NOT known to be durable.
    bool Close();

    /// Delete the underlying file from disk.
    bool Remove();

    /// Get the timestamp of the last record (for retention checks).
    TimestampMs LastTimestamp() const { return last_timestamp_; }

  private:
    bool OpenExisting() const;
    void RebuildIndex();
    bool RewriteRecovered();
    /// Reads and checks the record at `pos`; its size in bytes, 0 if invalid.
    std::size_t ReadRecord(std::size_t pos, std::size_t limit, Message& out) const;

    std::string filepath_;
    Offset base_offset_;
    Offset next_offset_;
    std::size_t file_size_ = 0;
    TimestampMs last_timestamp_ = 0;

    // offset → byte position in file
    std::map<Offset, std::size_t> index_;

    Disk& disk_;
    // Opened on first use and kept: opening the file on every Fetch costs an
    // open() + path walk, and on Windows it can trigger an antivirus scan of a
    // file that was just written (measured: ~13 ms on the event loop per
    // Fetch, see docs/loopmq/02 section 7).
    mutable std::shared_ptr<DiskFile> file_;
    bool writable_ = false;

    FsyncPolicy fsync_policy_;
    std::size_t sync_count_ = 0;
    bool io_failed_ = false;   // the file can no longer be trusted: no more writes
};

}  // namespace mq
