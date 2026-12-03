#include "storage/state_store.hpp"

#include <cstdio>
#include <filesystem>
#include <fstream>
#include <sstream>

#include "common/logger.hpp"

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
#include <fcntl.h>
#include <unistd.h>
#endif

namespace mq {

bool StateStore::Key::operator<(const Key& o) const {
    if (group != o.group) return group < o.group;
    if (topic != o.topic) return topic < o.topic;
    return partition < o.partition;
}

StateStore::StateStore(std::string filepath)
    : filepath_(std::move(filepath)) {
    // A commit can arrive before any partition created the data directory.
    auto dir = std::filesystem::path(filepath_).parent_path();
    if (!dir.empty()) {
        std::error_code ec;
        std::filesystem::create_directories(dir, ec);
    }
    LoadFromDisk();
}

bool StateStore::SaveOffset(const ConsumerGroupId& group, const TopicName& topic,
                            PartitionId partition, Offset offset) {
    return SaveOffsets({Entry{group, topic, partition, offset}});
}

bool StateStore::SaveOffsets(const std::vector<Entry>& entries) {
    if (entries.empty()) return true;
    // Durable before the broker answers OK: a consumer that saw "committed"
    // must never be sent those messages again after a broker crash.
    // Cost: one fsync + rename per CALL (the broker batches every commit that
    // arrived while the previous write was running into one call), and the
    // file is rewritten whole (O(groups x partitions)); fine at this scale.
    // Kafka instead appends to the internal __consumer_offsets topic and
    // compacts it.
    std::lock_guard<std::mutex> writer(write_mu_);
    std::map<Key, Offset> next;
    {
        std::lock_guard<std::mutex> lock(mu_);
        next = offsets_;
    }
    for (const auto& e : entries) {
        next[{e.group, e.topic, e.partition}] = e.offset;
    }
    // The slow part runs on the copy, without mu_: readers (OffsetFetch on
    // the event loop) never wait for the disk, and never see an offset that
    // is not durable yet.
    if (!FlushToDisk(next)) return false;
    std::lock_guard<std::mutex> lock(mu_);
    offsets_ = std::move(next);
    ++flush_count_;
    return true;
}

std::size_t StateStore::FlushCount() const {
    std::lock_guard<std::mutex> lock(mu_);
    return flush_count_;
}

Offset StateStore::LoadOffset(const ConsumerGroupId& group, const TopicName& topic,
                              PartitionId partition) const {
    std::lock_guard<std::mutex> lock(mu_);
    auto it = offsets_.find({group, topic, partition});
    if (it != offsets_.end()) {
        return it->second;
    }
    return -1;
}

// Durable, atomic replace of the whole offsets file:
//   1. write everything to <file>.tmp
//   2. fsync(<file>.tmp)          data blocks reach the disk
//   3. rename(<file>.tmp, <file>) atomic: readers see old or new, never half
//   4. fsync(parent dir)          (POSIX) the rename itself survives power loss
// The old code opened <file> with O_TRUNC and wrote in place: a crash between
// truncate and write left an EMPTY file, i.e. every group forgot its position
// and re-consumed the topic from offset 0.
bool StateStore::FlushToDisk(const std::map<Key, Offset>& offsets) const {
    const std::string tmp = filepath_ + ".tmp";
    std::FILE* f = std::fopen(tmp.c_str(), "wb");
    if (f == nullptr) {
        MQ_LOG_WARN("Cannot write offset file: %s", tmp.c_str());
        return false;
    }
    for (const auto& [key, offset] : offsets) {
        std::fprintf(f, "%s|%s|%d|%lld\n", key.group.c_str(), key.topic.c_str(),
                     key.partition, static_cast<long long>(offset));
    }
    bool ok = std::fflush(f) == 0;  // stdio buffer -> kernel page cache
#ifdef _WIN32
    ok = ok && ::_commit(::_fileno(f)) == 0;  // FlushFileBuffers
#else
    ok = ok && ::fsync(::fileno(f)) == 0;     // page cache -> device
#endif
    ok = (std::fclose(f) == 0) && ok;
    if (!ok) {
        MQ_LOG_ERROR("Writing %s failed", tmp.c_str());
        std::remove(tmp.c_str());
        return false;
    }
#ifdef _WIN32
    // MoveFileEx with REPLACE_EXISTING is the atomic-replace primitive on NTFS;
    // WRITE_THROUGH returns only after the rename is flushed.
    if (!::MoveFileExA(tmp.c_str(), filepath_.c_str(),
                       MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
        MQ_LOG_ERROR("MoveFileEx(%s) failed: %lu", tmp.c_str(), ::GetLastError());
        return false;
    }
#else
    if (std::rename(tmp.c_str(), filepath_.c_str()) != 0) {
        MQ_LOG_ERROR("rename(%s) failed", tmp.c_str());
        return false;
    }
    auto dir = std::filesystem::path(filepath_).parent_path();
    if (dir.empty()) dir = ".";
    int dfd = ::open(dir.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (dfd >= 0) {
        ::fsync(dfd);
        ::close(dfd);
    }
#endif
    MQ_LOG_DEBUG("Flushed %zu offsets to %s", offsets.size(), filepath_.c_str());
    return true;
}

void StateStore::LoadFromDisk() {
    std::ifstream in(filepath_);
    if (!in.is_open()) return;

    std::string line;
    while (std::getline(in, line)) {
        std::istringstream ss(line);
        std::string group, topic, part_str, off_str;
        if (std::getline(ss, group, '|') &&
            std::getline(ss, topic, '|') &&
            std::getline(ss, part_str, '|') &&
            std::getline(ss, off_str)) {
            Key k;
            k.group = group;
            k.topic = topic;
            k.partition = std::stoi(part_str);
            offsets_[k] = std::stoll(off_str);
        }
    }
    MQ_LOG_INFO("Loaded %zu offsets from %s", offsets_.size(), filepath_.c_str());
}

}  // namespace mq
