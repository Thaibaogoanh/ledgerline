#pragma once

/// An in-memory disk with a page cache, for power-loss tests. Same model as
/// exchange/gateway-quarkus SimDisk.java:
///  - reads see the cache: what a process restarted after kill -9 sees;
///  - AfterPowerCut() keeps synced operations; every other one is,
///    independently, lost, kept, torn at 512-byte sectors or zero-filled;
///  - file names are separate from contents (durable only after SyncDir);
///  - a FAILED sync drops the dirty pages: a later successful one does not
///    save them;
///  - a sync covers only what was written before it STARTED.
/// Not thread-safe: callers must not overlap, except that one thread may wait
/// for another one's Sync() of the same file.

#include <algorithm>
#include <functional>
#include <map>
#include <random>
#include <string>
#include <utility>
#include <vector>

#include "storage/disk.hpp"

struct Killed {};  // thrown instead of performing an operation: kill -9 right there

enum class Loss { AllLost, AllKept, SizesWithoutData, Random };

class SimDisk final : public mq::Disk {
  public:
    using Bytes = std::vector<uint8_t>;

    // Fault injection; each fires once.
    int kill_in = -1;           // kill at the n-th operation from now (0 = the next)
    int fail_write_after = -1;  // the next write stores this many bytes (never all), then fails
    bool fail_truncate = false;
    bool fail_sync = false;
    std::size_t largest_read = 0;  // biggest buffer anybody asked to fill
    // Runs while a sync is in progress, with the size of the file being synced.
    std::function<void(std::size_t)> during_sync;

    std::size_t Operations() const { return ops_.size(); }

    bool CreateDirs(const std::string&) override { return true; }  // not modelled
    bool List(const std::string& dir, std::vector<std::string>& names) override {
        for (const auto& [path, inode] : names_) {
            if (mq::ParentDir(path) == dir) names.push_back(path.substr(dir.size() + 1));
        }
        return true;
    }
    bool Exists(const std::string& path) override { return names_.count(path) > 0; }

    std::unique_ptr<mq::DiskFile> Open(const std::string& path, bool create) override {
        auto it = names_.find(path);
        if (it == names_.end()) {
            if (!create) return nullptr;
            MaybeKill();
            it = names_.emplace(path, next_inode_++).first;
            cache_[it->second];
            ops_.push_back({Kind::Link, it->second, 0, {}, path, 0});
        }
        return std::make_unique<File>(*this, it->second);
    }
    bool Rename(const std::string& from, const std::string& to) override {
        MaybeKill();
        auto it = names_.find(from);
        if (it == names_.end()) return false;
        const int inode = it->second;
        names_.erase(it);
        names_[to] = inode;
        // One operation, so that no crash can keep half of it.
        ops_.push_back({Kind::Rename, inode, 0, Bytes(from.begin(), from.end()), to, 0});
        return true;
    }
    bool Remove(const std::string& path) override {
        MaybeKill();
        if (names_.erase(path) == 0) return false;
        ops_.push_back({Kind::Unlink, -1, 0, {}, path, 0});
        return true;
    }
    bool SyncDir(const std::string& dir) override {
        MaybeKill();
        ops_.push_back({Kind::SyncDir, -1, 0, {}, dir, ops_.size()});
        return true;
    }

    /// The disk found at the next boot if the power failed after the first
    /// `cut` operations.
    std::unique_ptr<SimDisk> AfterPowerCut(std::size_t cut, Loss loss, std::mt19937& rng) const {
        std::vector<char> durable(cut, 0), dropped(cut, 0);
        for (std::size_t i = 0; i < cut; ++i) {
            const Op& s = ops_[i];
            if (s.kind != Kind::Sync && s.kind != Kind::FailedSync && s.kind != Kind::SyncDir) continue;
            for (std::size_t j = 0; j < s.covers; ++j) {
                const Op& o = ops_[j];
                const bool data = (o.kind == Kind::Write || o.kind == Kind::Truncate) && o.inode == s.inode;
                const bool name = (o.kind == Kind::Link || o.kind == Kind::Rename || o.kind == Kind::Unlink) &&
                                  mq::ParentDir(o.path) == s.path;
                if ((s.kind == Kind::Sync && data && !dropped[j]) || (s.kind == Kind::SyncDir && name)) {
                    durable[j] = 1;
                } else if (s.kind == Kind::FailedSync && data && !durable[j]) {
                    dropped[j] = 1;
                }
            }
        }
        auto d = std::make_unique<SimDisk>();
        d->names_ = initial_names_;
        d->cache_ = initial_data_;
        d->next_inode_ = next_inode_;
        for (std::size_t i = 0; i < cut; ++i) {
            const Op& o = ops_[i];
            enum { kLost, kKept, kTorn, kZeroed } fate = kKept;
            if (!durable[i]) {
                switch (loss) {
                    case Loss::AllLost: fate = kLost; break;
                    case Loss::AllKept: fate = dropped[i] ? kLost : kKept; break;
                    case Loss::SizesWithoutData: fate = kZeroed; break;
                    case Loss::Random: fate = static_cast<decltype(fate)>(rng() % 4); break;
                }
            }
            if (fate == kLost) continue;
            switch (o.kind) {
                case Kind::Write: {
                    Bytes& file = d->cache_[o.inode];
                    Bytes data = o.data;
                    for (std::size_t k = 0; fate != kKept && k < data.size();) {
                        const std::size_t end = std::min(data.size(), k + 512 - (o.pos + k) % 512);
                        if (fate == kZeroed || rng() % 2 == 0) {
                            for (std::size_t b = k; b < end; ++b) {
                                data[b] = o.pos + b < file.size() ? file[o.pos + b] : 0;
                            }
                        }
                        k = end;
                    }
                    Apply(file, o.pos, data.data(), data.size());
                    break;
                }
                case Kind::Truncate: d->cache_[o.inode].resize(o.pos); break;
                case Kind::Link: d->names_[o.path] = o.inode; break;
                case Kind::Unlink: d->names_.erase(o.path); break;
                case Kind::Rename:
                    d->names_.erase(std::string(o.data.begin(), o.data.end()));
                    d->names_[o.path] = o.inode;
                    break;
                default: break;
            }
        }
        for (const auto& [path, inode] : d->names_) d->cache_[inode];
        d->initial_names_ = d->names_;
        d->initial_data_ = d->cache_;
        return d;
    }

  private:
    enum class Kind { Write, Truncate, Sync, FailedSync, Link, Rename, Unlink, SyncDir };
    struct Op {
        Kind kind;
        int inode;
        std::size_t pos;     // Write: position; Truncate: new size
        Bytes data;          // Write: bytes; Rename: the old name
        std::string path;    // Link, Unlink: the name; Rename: the new name; SyncDir: the directory
        std::size_t covers;  // syncs: operations recorded before it started
    };

    class File final : public mq::DiskFile {
      public:
        File(SimDisk& disk, int inode) : d_(disk), inode_(inode) {}

        bool WriteAt(uint64_t pos, const uint8_t* data, std::size_t len) override {
            d_.MaybeKill();
            const bool fail = d_.fail_write_after >= 0 && len > 0;
            if (fail) {
                len = std::min(len - 1, static_cast<std::size_t>(d_.fail_write_after));
                d_.fail_write_after = -1;
            }
            Apply(d_.cache_[inode_], pos, data, len);
            d_.ops_.push_back({Kind::Write, inode_, static_cast<std::size_t>(pos),
                               Bytes(data, data + len), {}, 0});
            return !fail;
        }
        std::size_t ReadAt(uint64_t pos, uint8_t* out, std::size_t len) override {
            d_.largest_read = std::max(d_.largest_read, len);
            const Bytes& f = d_.cache_[inode_];
            if (pos >= f.size()) return 0;
            len = std::min(len, f.size() - static_cast<std::size_t>(pos));
            std::copy_n(f.begin() + static_cast<std::ptrdiff_t>(pos), len, out);
            return len;
        }
        bool Truncate(uint64_t size) override {
            d_.MaybeKill();
            if (std::exchange(d_.fail_truncate, false)) return false;
            d_.cache_[inode_].resize(static_cast<std::size_t>(size));
            d_.ops_.push_back({Kind::Truncate, inode_, static_cast<std::size_t>(size), {}, {}, 0});
            return true;
        }
        uint64_t Size() override { return d_.cache_[inode_].size(); }

      private:
        bool DoSync() override {
            d_.MaybeKill();
            const std::size_t covers = d_.ops_.size();
            const bool fail = std::exchange(d_.fail_sync, false);
            if (auto hook = std::exchange(d_.during_sync, nullptr)) hook(d_.cache_[inode_].size());
            d_.ops_.push_back({fail ? Kind::FailedSync : Kind::Sync, inode_, 0, {}, {}, covers});
            return !fail;
        }
        SimDisk& d_;
        int inode_;
    };

    static void Apply(Bytes& file, std::size_t pos, const uint8_t* data, std::size_t len) {
        if (len == 0) return;
        if (file.size() < pos + len) file.resize(pos + len);
        std::copy_n(data, len, file.begin() + static_cast<std::ptrdiff_t>(pos));
    }
    void MaybeKill() {
        if (kill_in >= 0 && kill_in-- == 0) throw Killed{};
    }

    std::vector<Op> ops_;
    std::map<std::string, int> names_, initial_names_;
    std::map<int, Bytes> cache_, initial_data_;
    int next_inode_ = 0;
};
