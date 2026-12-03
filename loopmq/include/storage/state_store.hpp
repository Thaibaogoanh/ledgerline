#pragma once

#include <map>
#include <mutex>
#include <string>

#include "common/types.hpp"

namespace mq {

/// StateStore persists consumer group offsets.
/// Key: {group_id, topic, partition} → Value: committed offset.
class StateStore {
  public:
    explicit StateStore(std::string filepath = "data/offsets.dat");

    /// Save the committed offset for a consumer group/topic/partition.
    /// Returns false if the offset could not be made durable.
    bool SaveOffset(const ConsumerGroupId& group, const TopicName& topic,
                    PartitionId partition, Offset offset);

    /// Load the last committed offset. Returns -1 if not found.
    Offset LoadOffset(const ConsumerGroupId& group, const TopicName& topic,
                      PartitionId partition) const;

    /// Persist all offsets to disk (atomic replace + fsync). Caller holds mu_.
    bool FlushToDisk() const;

    /// Load offsets from disk.
    void LoadFromDisk();

  private:
    struct Key {
        ConsumerGroupId group;
        TopicName topic;
        PartitionId partition;
        bool operator<(const Key& o) const;
    };

    std::string filepath_;
    mutable std::mutex mu_;
    std::map<Key, Offset> offsets_;
};

}  // namespace mq
