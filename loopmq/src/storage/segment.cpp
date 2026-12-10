#include "storage/segment.hpp"

#include <algorithm>
#include <chrono>

#include "common/logger.hpp"
#include "message/serialization.hpp"

namespace mq {

Segment::Segment(std::string filepath, Offset base_offset,
                 FsyncPolicy fsync_policy, Disk& disk)
    : filepath_(std::move(filepath)),
      base_offset_(base_offset),
      next_offset_(base_offset),
      disk_(disk),
      fsync_policy_(fsync_policy) {
    if (disk_.Exists(filepath_)) RebuildIndex();
}

bool Segment::OpenExisting() const {
    if (!file_) {
        file_ = disk_.Open(filepath_, false);
        if (!file_) MQ_LOG_ERROR("Cannot open segment %s", filepath_.c_str());
    }
    return file_ != nullptr;
}

std::size_t Segment::ReadRecord(std::size_t pos, std::size_t limit, Message& out) const {
    uint8_t size_buf[4];
    if (limit - pos < 4 || file_->ReadAt(pos, size_buf, 4) < 4) return 0;
    const std::size_t record_bytes = std::size_t{4} + PeekRecordSize(size_buf, 4);
    // Checked BEFORE allocating: in a torn tail the size can be any 32 bits.
    if (record_bytes > limit - pos) return 0;
    std::vector<uint8_t> record(record_bytes);
    if (file_->ReadAt(pos, record.data(), record_bytes) < record_bytes) return 0;
    return Deserialize(record.data(), record.size(), out) ? record_bytes : 0;
}

void Segment::RebuildIndex() {
    MQ_LOG_INFO("Rebuilding index for segment: %s", filepath_.c_str());
    if (!OpenExisting()) {
        io_failed_ = true;  // appending now would overwrite records we cannot see
        return;
    }
    const std::size_t on_disk = static_cast<std::size_t>(file_->Size());

    // Stop at the first record that is truncated, fails its CRC or is not the
    // next offset: everything from there on is treated as a torn tail.
    Message msg;
    while (const std::size_t n = ReadRecord(file_size_, on_disk, msg)) {
        if (msg.offset != next_offset_) break;
        index_[next_offset_++] = file_size_;
        last_timestamp_ = msg.timestamp_ms;
        file_size_ += n;
        msg = Message{};
    }
    if (file_size_ < on_disk) {
        MQ_LOG_WARN("Torn or corrupt record at byte %zu of %zu in %s; ignoring the rest",
                    file_size_, on_disk, filepath_.c_str());
    }
    MQ_LOG_INFO("Rebuilt index: %zu records, next_offset=%lld",
                index_.size(), static_cast<long long>(next_offset_));
}

/// Write the recovered bytes over themselves. An fsync alone is not enough: if
/// the previous process died after a FAILED fsync, the page cache still shows
/// the records but the kernel marked those pages clean, so fsync would succeed
/// without writing them. Writing makes them dirty again. The bytes are
/// identical, so a power cut in the middle cannot damage a durable record.
bool Segment::RewriteRecovered() {
    std::vector<uint8_t> buf(std::min<std::size_t>(file_size_, std::size_t{1} << 20));
    for (std::size_t pos = 0; pos < file_size_;) {
        const std::size_t n = std::min(buf.size(), file_size_ - pos);
        if (file_->ReadAt(pos, buf.data(), n) < n || !file_->WriteAt(pos, buf.data(), n)) {
            return false;
        }
        pos += n;
    }
    return true;
}

bool Segment::PrepareAppend() {
    if (writable_) return true;
    if (io_failed_) return false;

    if (!file_) file_ = disk_.Open(filepath_, true);
    if (!file_) {
        MQ_LOG_ERROR("Failed to open segment file: %s", filepath_.c_str());
        return false;
    }
    // Cut off a torn tail left by a crash before appending anything.
    bool ok = file_->Size() <= file_size_ || file_->Truncate(file_size_);
    if (fsync_policy_ != FsyncPolicy::Never) {
        // The name every time, not only when the file was just created: the
        // process that created it may have died before its directory fsync.
        ok = ok && RewriteRecovered() && file_->Sync() && disk_.SyncDir(ParentDir(filepath_));
    }
    if (!ok) {
        MQ_LOG_ERROR("Cannot make segment %s ready for appends", filepath_.c_str());
        io_failed_ = true;
        return false;
    }
    writable_ = true;
    return true;
}

Offset Segment::Append(const Message& msg) {
    if (!PrepareAppend()) {
        MQ_LOG_ERROR("Cannot append: segment %s not writable", filepath_.c_str());
        return -1;
    }

    Message stored = msg;
    stored.offset = next_offset_;
    if (stored.timestamp_ms == 0) {
        auto now = std::chrono::system_clock::now();
        stored.timestamp_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                  now.time_since_epoch())
                                  .count();
    }

    std::vector<uint8_t> record = Serialize(stored);

    if (!file_->WriteAt(file_size_, record.data(), record.size())) {
        MQ_LOG_ERROR("Write failed on %s", filepath_.c_str());
        // Disk full is temporary, so the segment stays usable. The next append
        // overwrites the half record, but if it is shorter the rest of the old
        // bytes stays behind it, and those are the producer's: they could
        // look like a valid record to recovery. Cut them off.
        if (!file_->Truncate(file_size_)) {
            io_failed_ = true;
            writable_ = false;
        }
        return -1;
    }

    if (fsync_policy_ == FsyncPolicy::EveryAppend && !Flush()) return -1;

    // Only index the record once it is fully written (and synced if required).
    index_[next_offset_] = file_size_;
    file_size_ += record.size();
    last_timestamp_ = stored.timestamp_ms;

    return next_offset_++;
}

std::vector<Message> Segment::ReadFrom(Offset start,
                                        std::size_t max_records) const {
    std::vector<Message> out;
    auto it = index_.lower_bound(start);
    if (it == index_.end() || !OpenExisting()) return out;

    for (; it != index_.end() && out.size() < max_records; ++it) {
        Message msg;
        if (ReadRecord(it->second, file_size_, msg) == 0) {
            MQ_LOG_WARN("Cannot read offset %lld in %s",
                        static_cast<long long>(it->first), filepath_.c_str());
            continue;
        }
        out.push_back(std::move(msg));
    }

    return out;
}

bool Segment::Flush() {
    if (io_failed_) return false;
    if (!writable_ || fsync_policy_ == FsyncPolicy::Never) return true;
    if (!file_->Sync()) {
        MQ_LOG_ERROR("fsync failed on %s", filepath_.c_str());
        io_failed_ = true;
        writable_ = false;
        return false;
    }
    ++sync_count_;
    return true;
}

bool Segment::Close() {
    const bool ok = Flush();
    file_.reset();  // closes the fd unless a Sync() in flight still holds it
    writable_ = false;
    return ok;
}

bool Segment::Remove() {
    file_.reset();  // Windows cannot delete an open file
    writable_ = false;
    if (!disk_.Remove(filepath_)) {
        MQ_LOG_ERROR("Cannot remove segment file: %s", filepath_.c_str());
        return false;
    }
    MQ_LOG_INFO("Removed segment file: %s", filepath_.c_str());
    return true;
}

}  // namespace mq
