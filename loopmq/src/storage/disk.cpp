#include "storage/disk.hpp"

#include <algorithm>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <system_error>

#include "common/logger.hpp"

#include <fcntl.h>
#include <sys/stat.h>
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <io.h>
#else
#include <unistd.h>
#endif

namespace mq {

namespace fs = std::filesystem;

namespace {

#ifdef _WIN32

class RealFile final : public DiskFile {
  public:
    // Two handles: Windows serializes the operations of one synchronous
    // handle, so appends would wait for a FlushFileBuffers running on it.
    RealFile(int fd, int sync_fd) : fd_(fd), sync_fd_(sync_fd) {}
    ~RealFile() override {
        ::_close(fd_);
        ::_close(sync_fd_);
    }

    bool WriteAt(uint64_t pos, const uint8_t* data, std::size_t len) override {
        if (::_lseeki64(fd_, static_cast<__int64>(pos), SEEK_SET) < 0) return false;
        while (len > 0) {
            const int n = ::_write(fd_, data, static_cast<unsigned>(std::min(len, kMaxIo)));
            if (n <= 0) return false;
            data += n;
            len -= static_cast<std::size_t>(n);
        }
        return true;
    }
    std::size_t ReadAt(uint64_t pos, uint8_t* out, std::size_t len) override {
        if (::_lseeki64(fd_, static_cast<__int64>(pos), SEEK_SET) < 0) return 0;
        std::size_t done = 0;
        while (done < len) {
            const int n = ::_read(fd_, out + done, static_cast<unsigned>(std::min(len - done, kMaxIo)));
            if (n <= 0) break;
            done += static_cast<std::size_t>(n);
        }
        return done;
    }
    bool Truncate(uint64_t size) override {
        return ::_chsize_s(fd_, static_cast<__int64>(size)) == 0;
    }
    uint64_t Size() override {
        const __int64 n = ::_filelengthi64(fd_);
        return n < 0 ? 0 : static_cast<uint64_t>(n);
    }

  private:
    static constexpr std::size_t kMaxIo = std::size_t{1} << 30;
    bool DoSync() override { return ::_commit(sync_fd_) == 0; }
    int fd_;
    int sync_fd_;
};

#else

class RealFile final : public DiskFile {
  public:
    explicit RealFile(int fd) : fd_(fd) {}
    ~RealFile() override { ::close(fd_); }

    bool WriteAt(uint64_t pos, const uint8_t* data, std::size_t len) override {
        while (len > 0) {
            const ssize_t n = ::pwrite(fd_, data, len, static_cast<off_t>(pos));
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return false;
            data += n;
            pos += static_cast<uint64_t>(n);
            len -= static_cast<std::size_t>(n);
        }
        return true;
    }
    std::size_t ReadAt(uint64_t pos, uint8_t* out, std::size_t len) override {
        std::size_t done = 0;
        while (done < len) {
            const ssize_t n = ::pread(fd_, out + done, len - done, static_cast<off_t>(pos + done));
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) break;
            done += static_cast<std::size_t>(n);
        }
        return done;
    }
    bool Truncate(uint64_t size) override {
        return ::ftruncate(fd_, static_cast<off_t>(size)) == 0;
    }
    uint64_t Size() override {
        struct stat st {};
        return ::fstat(fd_, &st) == 0 ? static_cast<uint64_t>(st.st_size) : 0;
    }

  private:
    bool DoSync() override { return ::fsync(fd_) == 0; }
    int fd_;
};

#endif

class RealDisk final : public Disk {
  public:
    bool CreateDirs(const std::string& dir) override {
        std::error_code ec;
        std::vector<fs::path> missing;
        for (fs::path p = fs::absolute(dir, ec).lexically_normal();
             !p.empty() && !fs::exists(p, ec); p = p.parent_path()) {
            missing.push_back(p);
            if (p == p.parent_path()) break;
        }
        fs::create_directories(dir, ec);
        if (!fs::is_directory(dir, ec)) return false;
        return std::all_of(missing.rbegin(), missing.rend(), [this](const fs::path& p) {
            return SyncDir(p.parent_path().string());
        });
    }

    bool List(const std::string& dir, std::vector<std::string>& names) override {
        std::error_code ec;
        fs::directory_iterator it(dir, ec);
        for (; !ec && it != fs::directory_iterator(); it.increment(ec)) {
            if (it->is_regular_file(ec)) names.push_back(it->path().filename().string());
        }
        return !ec;
    }

    bool Exists(const std::string& path) override {
        std::error_code ec;
        return fs::exists(path, ec);
    }

    std::unique_ptr<DiskFile> Open(const std::string& path, bool create) override {
#ifdef _WIN32
        const int flags = _O_RDWR | _O_BINARY | _O_NOINHERIT;
        const int fd = ::_open(path.c_str(), flags | (create ? _O_CREAT : 0), _S_IREAD | _S_IWRITE);
        if (fd < 0) return nullptr;
        const int sync_fd = ::_open(path.c_str(), flags);
        if (sync_fd < 0) {
            ::_close(fd);
            return nullptr;
        }
        return std::make_unique<RealFile>(fd, sync_fd);
#else
        const int fd = ::open(path.c_str(), O_RDWR | O_CLOEXEC | (create ? O_CREAT : 0), 0644);
        return fd < 0 ? nullptr : std::make_unique<RealFile>(fd);
#endif
    }

    bool Rename(const std::string& from, const std::string& to) override {
#ifdef _WIN32
        // The atomic-replace primitive on NTFS; WRITE_THROUGH returns only
        // after the rename is flushed.
        return ::MoveFileExA(from.c_str(), to.c_str(),
                             MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) != 0;
#else
        return std::rename(from.c_str(), to.c_str()) == 0;
#endif
    }

    bool Remove(const std::string& path) override {
        std::error_code ec;
        return fs::remove(path, ec) && !ec;
    }

    /// POSIX: a created, renamed or removed name is durable only once its
    /// directory is fsynced. NTFS journals metadata itself: nothing to do.
    bool SyncDir(const std::string& dir) override {
#ifdef _WIN32
        (void)dir;
        return true;
#else
        const int fd = ::open(dir.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if (fd < 0) {
            MQ_LOG_ERROR("Cannot open directory %s: %s", dir.c_str(), std::strerror(errno));
            return false;
        }
        const bool ok = ::fsync(fd) == 0;
        if (!ok) {
            MQ_LOG_ERROR("fsync of directory %s failed: %s", dir.c_str(), std::strerror(errno));
        }
        ::close(fd);
        return ok;
#endif
    }
};

}  // namespace

Disk& Disk::Real() {
    static RealDisk disk;
    return disk;
}

std::string ParentDir(const std::string& path) {
    const std::string dir = fs::path(path).parent_path().string();
    return dir.empty() ? "." : dir;
}

}  // namespace mq
