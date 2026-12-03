#include "storage/segment.hpp"

#include <algorithm>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <stdexcept>
#include <system_error>

#include "common/logger.hpp"
#include "message/serialization.hpp"

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#else
#include <fcntl.h>
#include <unistd.h>
#endif

namespace mq {

namespace {

int OpenSyncFd(const std::string& path) {
#ifdef _WIN32
    // _commit() maps to FlushFileBuffers, which needs write access.
    return ::_open(path.c_str(), _O_RDWR | _O_BINARY);
#else
    return ::open(path.c_str(), O_RDWR | O_CLOEXEC);
#endif
}

int FsyncFd(int fd) {
#ifdef _WIN32
    return ::_commit(fd);
#else
    return ::fsync(fd);
#endif
}

void CloseFd(int fd) {
#ifdef _WIN32
    ::_close(fd);
#else
    ::close(fd);
#endif
}

/// On POSIX, a newly created file is only durable once its directory entry
/// is synced too. NTFS journals metadata, so there is nothing to do on Windows.
void SyncParentDir(const std::string& path) {
#ifndef _WIN32
    auto dir = std::filesystem::path(path).parent_path();
    if (dir.empty()) dir = ".";
    int fd = ::open(dir.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd >= 0) {
        if (::fsync(fd) != 0) {
            MQ_LOG_WARN("fsync of directory %s failed: %s", dir.c_str(),
                        std::strerror(errno));
        }
        ::close(fd);
    }
#else
    (void)path;
#endif
}

}  // namespace

SyncHandle::~SyncHandle() {
    if (fd >= 0) CloseFd(fd);
}

bool SyncHandle::Sync() const {
    return fd >= 0 && FsyncFd(fd) == 0;
}

Segment::Segment(std::string filepath, Offset base_offset,
                 FsyncPolicy fsync_policy)
    : filepath_(std::move(filepath)),
      base_offset_(base_offset),
      next_offset_(base_offset),
      fsync_policy_(fsync_policy) {
    std::error_code ec;
    if (std::filesystem::exists(filepath_, ec) &&
        std::filesystem::file_size(filepath_, ec) > 0) {
        // Existing data: rebuild the index only. The file is opened for
        // writing lazily on the first Append, so sealed segments are never
        // modified (and never truncated) by recovery.
        RebuildIndex();
        return;
    }
    OpenForAppend();
}

Segment::~Segment() {
    if (file_.is_open()) {
        file_.flush();
        file_.close();
    }
    CloseSyncHandle();
}

Segment::Segment(Segment&& other) noexcept
    : filepath_(std::move(other.filepath_)),
      base_offset_(other.base_offset_),
      next_offset_(other.next_offset_),
      file_size_(other.file_size_),
      last_timestamp_(other.last_timestamp_),
      index_(std::move(other.index_)),
      file_(std::move(other.file_)),
      reader_(std::move(other.reader_)),
      writable_(other.writable_),
      fsync_policy_(other.fsync_policy_),
      sync_(std::move(other.sync_)),
      sync_count_(other.sync_count_),
      io_failed_(other.io_failed_) {
    other.writable_ = false;
}

Segment& Segment::operator=(Segment&& other) noexcept {
    if (this != &other) {
        if (file_.is_open()) file_.close();
        CloseSyncHandle();
        filepath_ = std::move(other.filepath_);
        base_offset_ = other.base_offset_;
        next_offset_ = other.next_offset_;
        file_size_ = other.file_size_;
        last_timestamp_ = other.last_timestamp_;
        index_ = std::move(other.index_);
        file_ = std::move(other.file_);
        reader_ = std::move(other.reader_);
        writable_ = other.writable_;
        fsync_policy_ = other.fsync_policy_;
        sync_ = std::move(other.sync_);
        sync_count_ = other.sync_count_;
        io_failed_ = other.io_failed_;
        other.writable_ = false;
    }
    return *this;
}

void Segment::OpenForAppend() {
    if (io_failed_) return;

    std::error_code ec;
    const bool existed = std::filesystem::exists(filepath_, ec);

    if (existed) {
        // Cut off a torn tail left by a crash before appending anything.
        auto on_disk = std::filesystem::file_size(filepath_, ec);
        if (!ec && on_disk > file_size_) {
            MQ_LOG_WARN("Truncating torn tail of %s: %llu -> %zu bytes",
                        filepath_.c_str(),
                        static_cast<unsigned long long>(on_disk), file_size_);
            std::filesystem::resize_file(filepath_, file_size_, ec);
            if (ec) {
                MQ_LOG_ERROR("Failed to truncate %s: %s", filepath_.c_str(),
                             ec.message().c_str());
                io_failed_ = true;
                return;
            }
        }
    } else {
        std::ofstream create(filepath_, std::ios::out | std::ios::binary);
    }

    file_.open(filepath_,
               std::ios::in | std::ios::out | std::ios::binary | std::ios::app);
    if (!file_.is_open()) {
        MQ_LOG_ERROR("Failed to open segment file: %s", filepath_.c_str());
        return;
    }

    if (fsync_policy_ != FsyncPolicy::Never) {
        int fd = OpenSyncFd(filepath_);
        if (fd < 0) {
            MQ_LOG_ERROR("Failed to open sync handle for %s: %s",
                         filepath_.c_str(), std::strerror(errno));
            file_.close();
            return;
        }
        sync_ = std::make_shared<SyncHandle>(fd);
        if (!existed) SyncParentDir(filepath_);
    }

    writable_ = true;
    MQ_LOG_DEBUG("Opened segment %s (base_offset=%lld)", filepath_.c_str(),
                 static_cast<long long>(base_offset_));
}

void Segment::RebuildIndex() {
    MQ_LOG_INFO("Rebuilding index for segment: %s", filepath_.c_str());
    std::ifstream in(filepath_, std::ios::binary);
    if (!in.is_open()) return;

    index_.clear();
    std::size_t pos = 0;

    // Stop at the first record that is truncated or fails its CRC: everything
    // from there on is treated as a torn tail.
    while (true) {
        uint8_t size_buf[4];
        in.read(reinterpret_cast<char*>(size_buf), 4);
        if (in.gcount() < 4) break;

        uint32_t total_size = PeekRecordSize(size_buf, 4);
        if (total_size == 0) break;

        std::size_t record_bytes = 4 + total_size;
        std::vector<uint8_t> record(record_bytes);
        std::memcpy(record.data(), size_buf, 4);
        in.read(reinterpret_cast<char*>(record.data() + 4),
                static_cast<std::streamsize>(total_size));
        if (static_cast<std::size_t>(in.gcount()) < total_size) break;

        Message msg;
        if (!Deserialize(record.data(), record.size(), msg)) {
            MQ_LOG_WARN("Corrupt record at byte %zu in %s; ignoring the rest",
                        pos, filepath_.c_str());
            break;
        }
        index_[msg.offset] = pos;
        next_offset_ = msg.offset + 1;
        last_timestamp_ = msg.timestamp_ms;
        pos += record_bytes;
    }

    file_size_ = pos;
    MQ_LOG_INFO("Rebuilt index: %zu records, next_offset=%lld",
                index_.size(), static_cast<long long>(next_offset_));
}

bool Segment::SyncToDisk() {
    if (!sync_) return false;
    if (!sync_->Sync()) {
        // After a failed fsync the kernel may have dropped the dirty pages;
        // retrying can falsely succeed. Stop accepting writes instead.
        MQ_LOG_ERROR("fsync failed on %s: %s", filepath_.c_str(),
                     std::strerror(errno));
        io_failed_ = true;
        writable_ = false;
        return false;
    }
    ++sync_count_;
    return true;
}

Offset Segment::Append(const Message& msg) {
    if (!writable_ || !file_.is_open()) {
        OpenForAppend();
        if (!writable_) {
            MQ_LOG_ERROR("Cannot append: segment %s not writable",
                         filepath_.c_str());
            return -1;
        }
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

    file_.write(reinterpret_cast<const char*>(record.data()),
                static_cast<std::streamsize>(record.size()));
    file_.flush();
    if (!file_.good()) {
        MQ_LOG_ERROR("Write failed on %s", filepath_.c_str());
        io_failed_ = true;
        writable_ = false;
        return -1;
    }

    if (fsync_policy_ == FsyncPolicy::EveryAppend && !SyncToDisk()) {
        return -1;
    }

    // Only index the record once it is fully written (and synced if required).
    index_[next_offset_] = file_size_;
    file_size_ += record.size();
    last_timestamp_ = stored.timestamp_ms;

    return next_offset_++;
}

std::vector<Message> Segment::ReadFrom(Offset start,
                                        std::size_t max_records) const {
    std::vector<Message> out;
    if (index_.empty()) return out;

    auto it = index_.lower_bound(start);
    if (it == index_.end()) return out;

    if (!reader_.is_open()) {
        reader_.open(filepath_, std::ios::binary);
        if (!reader_.is_open()) {
            MQ_LOG_ERROR("Cannot open segment for reading: %s", filepath_.c_str());
            return out;
        }
    }
    // A previous read may have hit EOF (the file has grown since): clear the
    // state; seekg below also drops the stream's stale read buffer.
    reader_.clear();
    std::ifstream& in = reader_;

    for (; it != index_.end() && out.size() < max_records; ++it) {
        in.seekg(static_cast<std::streamoff>(it->second));

        uint8_t size_buf[4];
        in.read(reinterpret_cast<char*>(size_buf), 4);
        if (in.gcount() < 4) break;

        uint32_t total_size = PeekRecordSize(size_buf, 4);
        if (total_size == 0) break;

        std::size_t record_bytes = 4 + total_size;
        std::vector<uint8_t> record(record_bytes);
        std::memcpy(record.data(), size_buf, 4);
        in.read(reinterpret_cast<char*>(record.data() + 4),
                static_cast<std::streamsize>(total_size));
        if (static_cast<std::size_t>(in.gcount()) < total_size) break;

        Message msg;
        if (Deserialize(record.data(), record.size(), msg)) {
            out.push_back(std::move(msg));
        } else {
            MQ_LOG_WARN("CRC mismatch at offset %lld in %s",
                        static_cast<long long>(it->first), filepath_.c_str());
        }
    }

    return out;
}

bool Segment::Flush() {
    if (!file_.is_open()) return !io_failed_;
    file_.flush();
    if (!file_.good()) {
        io_failed_ = true;
        writable_ = false;
        return false;
    }
    if (fsync_policy_ == FsyncPolicy::Never) return true;
    return SyncToDisk();
}

void Segment::Close() {
    if (file_.is_open()) {
        Flush();
        file_.close();
    }
    CloseSyncHandle();
    writable_ = false;
}

void Segment::CloseSyncHandle() {
    sync_.reset();  // closes the fd unless a Sync() in flight still holds it
}

void Segment::Remove() {
    Close();
    if (reader_.is_open()) reader_.close();  // Windows cannot delete an open file
    std::remove(filepath_.c_str());
    MQ_LOG_INFO("Removed segment file: %s", filepath_.c_str());
}

bool Segment::IsOpen() const {
    return file_.is_open() && writable_;
}

}  // namespace mq
