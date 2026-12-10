#include "storage/state_store.hpp"

#include <charconv>
#include <sstream>
#include <system_error>

#include "common/logger.hpp"

namespace mq {

namespace {

/// The whole range [first, last) must be one integer that fits.
template <typename Int>
bool ParseInt(const char* first, const char* last, Int& out) {
    const auto r = std::from_chars(first, last, out);
    return r.ec == std::errc() && r.ptr == last;
}

}  // namespace

bool StateStore::Key::operator<(const Key& o) const {
    if (group != o.group) return group < o.group;
    if (topic != o.topic) return topic < o.topic;
    return partition < o.partition;
}

StateStore::StateStore(std::string filepath, Disk& disk)
    : filepath_(std::move(filepath)), disk_(disk) {
    // A commit can arrive before any partition created the data directory.
    // SyncDir: the file found here may be a rename whose directory fsync never
    // ran, and these offsets are about to be reported as committed.
    const std::string dir = ParentDir(filepath_);
    if (!disk_.CreateDirs(dir) || !disk_.SyncDir(dir)) {
        MQ_LOG_ERROR("Cannot open the directory of %s", filepath_.c_str());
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
    std::ostringstream text;
    for (const auto& [key, offset] : offsets) {
        text << key.group << '|' << key.topic << '|' << key.partition << '|' << offset << '\n';
    }
    const std::string content = text.str();

    const std::string tmp = filepath_ + ".tmp";
    auto f = disk_.Open(tmp, true);
    const bool ok = f && f->Truncate(0) &&
                    f->WriteAt(0, reinterpret_cast<const uint8_t*>(content.data()), content.size()) &&
                    f->Sync();
    f.reset();  // Windows cannot rename an open file
    if (!ok) {
        MQ_LOG_ERROR("Writing %s failed", tmp.c_str());
        disk_.Remove(tmp);
        return false;
    }
    if (!disk_.Rename(tmp, filepath_) || !disk_.SyncDir(ParentDir(filepath_))) {
        MQ_LOG_ERROR("Replacing %s failed", filepath_.c_str());
        return false;
    }
    MQ_LOG_DEBUG("Flushed %zu offsets to %s", offsets.size(), filepath_.c_str());
    return true;
}

void StateStore::LoadFromDisk() {
    auto f = disk_.Exists(filepath_) ? disk_.Open(filepath_, false) : nullptr;
    if (!f) return;
    std::string content(static_cast<std::size_t>(f->Size()), '\0');
    content.resize(f->ReadAt(0, reinterpret_cast<uint8_t*>(content.data()), content.size()));
    std::istringstream in(content);

    std::string line;
    while (std::getline(in, line)) {
        // From the right: a topic cannot contain '|', a group can.
        const auto c = line.rfind('|');
        const auto b = c == std::string::npos || c == 0 ? std::string::npos : line.rfind('|', c - 1);
        const auto a = b == std::string::npos || b == 0 ? std::string::npos : line.rfind('|', b - 1);
        Key k;
        Offset offset = 0;
        if (a == std::string::npos ||
            !ParseInt(line.data() + b + 1, line.data() + c, k.partition) ||
            !ParseInt(line.data() + c + 1, line.data() + line.size(), offset)) {
            MQ_LOG_ERROR("Ignoring a malformed line in %s", filepath_.c_str());
            continue;
        }
        k.group = line.substr(0, a);
        k.topic = line.substr(a + 1, b - a - 1);
        offsets_[k] = offset;
    }
    MQ_LOG_INFO("Loaded %zu offsets from %s", offsets_.size(), filepath_.c_str());
}

}  // namespace mq
