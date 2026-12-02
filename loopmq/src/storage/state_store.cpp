#include "storage/state_store.hpp"

#include <fstream>
#include <sstream>

#include "common/logger.hpp"

namespace mq {

bool StateStore::Key::operator<(const Key& o) const {
    if (group != o.group) return group < o.group;
    if (topic != o.topic) return topic < o.topic;
    return partition < o.partition;
}

StateStore::StateStore(std::string filepath)
    : filepath_(std::move(filepath)) {
    LoadFromDisk();
}

void StateStore::SaveOffset(const ConsumerGroupId& group, const TopicName& topic,
                            PartitionId partition, Offset offset) {
    std::lock_guard<std::mutex> lock(mu_);
    offsets_[{group, topic, partition}] = offset;
    // Flush immediately for durability (simple approach)
    FlushToDisk();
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

void StateStore::FlushToDisk() const {
    // Simple text format: group|topic|partition|offset per line
    std::ofstream out(filepath_, std::ios::trunc);
    if (!out.is_open()) {
        MQ_LOG_WARN("Cannot write offset file: %s", filepath_.c_str());
        return;
    }
    for (const auto& [key, offset] : offsets_) {
        out << key.group << "|" << key.topic << "|"
            << key.partition << "|" << offset << "\n";
    }
    out.close();
    MQ_LOG_DEBUG("Flushed %zu offsets to %s", offsets_.size(), filepath_.c_str());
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
