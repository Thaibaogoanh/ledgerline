#pragma once

#include <fstream>
#include <map>
#include <memory>
#include <string>
#include <vector>

#include "common/types.hpp"
#include "message/message.hpp"

namespace mq {

/// The OS file handle a segment fsyncs through. Shared, so a thread can
/// fsync it OUTSIDE the partition lock while another thread rolls (closes)
/// the segment: the descriptor is closed only when the last owner lets go,
/// so the number can never be reused for another file under the fsync.
struct SyncHandle {
    explicit SyncHandle(int f) : fd(f) {}
    ~SyncHandle();
    SyncHandle(const SyncHandle&) = delete;
    SyncHandle& operator=(const SyncHandle&) = delete;
    /// fsync (POSIX) / FlushFileBuffers (Windows). True on success.
    bool Sync() const;
    int fd;
};

/// A Segment is a single WAL (Write-Ahead Log) file on disk.
/// Records are appended sequentially and can be read back by offset.
/// The segment maintains an in-memory index: offset → file position.
class Segment {
  public:
    /// @param filepath  Path to the segment file (e.g., "data/topic-0/00000000.log")
    /// @param base_offset  The offset of the first record in this segment
    /// @param fsync_policy When appended bytes are forced to stable storage
    ///
    /// Opening an existing file rebuilds the index and stops at the first
    /// truncated or corrupt record (a torn write from a crash). The garbage
    /// tail is cut off the first time the segment is opened for writing, so
    /// new records never land after unreadable bytes.
    Segment(std::string filepath, Offset base_offset,
            FsyncPolicy fsync_policy = FsyncPolicy::EveryAppend);
    ~Segment();

    // Non-copyable, movable
    Segment(const Segment&) = delete;
    Segment& operator=(const Segment&) = delete;
    Segment(Segment&& other) noexcept;
    Segment& operator=(Segment&& other) noexcept;

    /// Append a message to the segment. Returns the assigned offset, or -1 on
    /// I/O error (including a failed fsync, after which the segment refuses
    /// further writes: retrying fsync after failure is not safe).
    Offset Append(const Message& msg);

    /// Read messages starting from `start` offset, up to `max_records`.
    std::vector<Message> ReadFrom(Offset start, std::size_t max_records) const;

    Offset BaseOffset() const { return base_offset_; }
    Offset NextOffset() const { return next_offset_; }

    /// Current file size in bytes.
    std::size_t FileSize() const { return file_size_; }

    /// Push buffered bytes to the OS and, unless the policy is Never, fsync
    /// them to stable storage. Returns false on I/O error.
    bool Flush();

    /// Number of successful fsync calls (for tests and metrics).
    std::size_t SyncCount() const { return sync_count_; }

    /// Bytes of valid records. Smaller than the on-disk size only while a
    /// torn tail found during recovery has not been truncated yet.
    std::size_t ValidBytes() const { return file_size_; }

    /// Handle to fsync this segment from another thread (null when the
    /// policy is Never or the file is not open for writing).
    std::shared_ptr<SyncHandle> SyncRef() const { return sync_; }

    /// Record that an fsync done through SyncRef() failed: the segment then
    /// refuses writes, exactly like a failed inline fsync.
    void MarkIoFailed() {
        io_failed_ = true;
        writable_ = false;
    }

    /// Close the segment file. After this, Append() will fail.
    void Close();

    /// Delete the underlying file from disk.
    void Remove();

    /// Get the timestamp of the last record (for retention checks).
    TimestampMs LastTimestamp() const { return last_timestamp_; }

    /// Check if segment file is open for writing.
    bool IsOpen() const;

  private:
    void OpenForAppend();
    void RebuildIndex();
    bool SyncToDisk();
    void CloseSyncHandle();

    std::string filepath_;
    Offset base_offset_;
    Offset next_offset_;
    std::size_t file_size_ = 0;
    TimestampMs last_timestamp_ = 0;

    // offset → byte position in file
    std::map<Offset, std::size_t> index_;

    mutable std::fstream file_;
    // Read handle, opened on the first ReadFrom and kept: opening the file on
    // every Fetch costs an open() + path walk, and on Windows it can trigger
    // an antivirus scan of a file that was just written (measured: ~13 ms on
    // the event loop per Fetch, see docs/loopmq/02 section 7).
    mutable std::ifstream reader_;
    bool writable_ = false;

    FsyncPolicy fsync_policy_;
    std::shared_ptr<SyncHandle> sync_;  // separate OS handle used only for fsync
    std::size_t sync_count_ = 0;
    bool io_failed_ = false;   // set after a failed write/fsync; segment is then read-only
};

}  // namespace mq
