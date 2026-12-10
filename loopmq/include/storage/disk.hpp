#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

namespace mq {

/// An open file with positional I/O. There is no hidden file position: a
/// failed write cannot shift where the next one lands.
///
/// WriteAt / ReadAt / Truncate are serialized by the caller (the partition
/// lock). Sync() may run on another thread at the same time.
class DiskFile {
  public:
    virtual ~DiskFile() = default;

    virtual bool WriteAt(uint64_t pos, const uint8_t* data, std::size_t len) = 0;
    /// Returns the number of bytes read; fewer than `len` at end of file.
    virtual std::size_t ReadAt(uint64_t pos, uint8_t* out, std::size_t len) = 0;
    virtual bool Truncate(uint64_t size) = 0;
    virtual uint64_t Size() = 0;

    /// fsync (POSIX) / FlushFileBuffers (Windows). A failure is sticky: the
    /// kernel may have dropped the dirty pages and cleared the error, so a
    /// second fsync would succeed without having written them. The mutex
    /// makes a caller that arrives during an fsync see how that one ended.
    bool Sync() {
        std::lock_guard<std::mutex> lock(sync_mu_);
        if (!sync_failed_ && !DoSync()) sync_failed_ = true;
        return !sync_failed_;
    }

  private:
    virtual bool DoSync() = 0;

    std::mutex sync_mu_;
    bool sync_failed_ = false;
};

/// The file-system operations loopmq's storage needs. Production uses Real();
/// the power-loss tests use a simulated disk (tests/sim_disk.hpp).
/// Every bool is "true = success".
class Disk {
  public:
    virtual ~Disk() = default;

    static Disk& Real();

    /// Create missing directories, each one durable in its parent.
    virtual bool CreateDirs(const std::string& dir) = 0;
    /// Names of the regular files in `dir`.
    virtual bool List(const std::string& dir, std::vector<std::string>& names) = 0;
    virtual bool Exists(const std::string& path) = 0;
    /// Open for reading and writing; with `create`, create it if missing.
    /// Returns null on failure. A created file's NAME is durable only after
    /// SyncDir.
    virtual std::unique_ptr<DiskFile> Open(const std::string& path, bool create) = 0;
    /// Atomically replace `to`. Durable only after SyncDir.
    virtual bool Rename(const std::string& from, const std::string& to) = 0;
    /// Durable only after SyncDir.
    virtual bool Remove(const std::string& path) = 0;
    virtual bool SyncDir(const std::string& dir) = 0;
};

/// Directory part of a path ("." if there is none).
std::string ParentDir(const std::string& path);

}  // namespace mq
