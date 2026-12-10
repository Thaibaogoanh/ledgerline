#pragma once

#include <map>
#include <mutex>
#include <string>
#include <vector>

#include "common/types.hpp"
#include "storage/disk.hpp"

namespace mq {

/// StateStore persists consumer group offsets.
/// Key: {group_id, topic, partition} → Value: committed offset.
class StateStore {
  public:
    explicit StateStore(std::string filepath = "data/offsets.dat",
                        Disk& disk = Disk::Real());

    struct Entry {
        ConsumerGroupId group;
        TopicName topic;
        PartitionId partition = 0;
        Offset offset = -1;
    };

    /// Save the committed offset for a consumer group/topic/partition.
    /// Returns false if the offset could not be made durable.
    bool SaveOffset(const ConsumerGroupId& group, const TopicName& topic,
                    PartitionId partition, Offset offset);

    /// Group commit for offsets: apply many commits with ONE file rewrite +
    /// fsync. LoadOffset() sees them only after they are durable, and it is
    /// never blocked by the disk write (the file is written from a copy).
    bool SaveOffsets(const std::vector<Entry>& entries);

    /// Number of times the offsets file was rewritten (tests, metrics).
    std::size_t FlushCount() const;

    /// Load the last committed offset. Returns -1 if not found.
    Offset LoadOffset(const ConsumerGroupId& group, const TopicName& topic,
                      PartitionId partition) const;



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
    Disk& disk_;
    mutable std::mutex mu_;        // guards offsets_ and flush_count_; never held across I/O
    std::mutex write_mu_;          // serializes writers (they rewrite the whole file)
    std::map<Key, Offset> offsets_;
    std::size_t flush_count_ = 0;

    /// Persist `offsets` to disk (atomic replace + fsync).
    bool FlushToDisk(const std::map<Key, Offset>& offsets) const;
};

}  // namespace mq
