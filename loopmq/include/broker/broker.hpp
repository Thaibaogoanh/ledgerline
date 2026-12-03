#pragma once

#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

#include "common/config.hpp"
#include "network/protocol.hpp"
#include "network/tcp.hpp"
#include "storage/partition.hpp"
#include "storage/state_store.hpp"

namespace mq {

class Broker {
  public:
    explicit Broker(BrokerConfig config);
    ~Broker();

    /// Start the broker: open TCP server and begin accepting clients.
    /// Returns false if the port cannot be bound.
    bool Start();

    /// Stop the broker: close TCP server and cleanup.
    void Stop();

    bool IsRunning() const;

    // ---- Topic management ----
    /// Create a topic with num_partitions partitions.
    void CreateTopic(const TopicName& name, int num_partitions = 1);

    /// Get or auto-create a single partition.
    PartitionLog* GetOrCreatePartition(const TopicName& topic, PartitionId partition);

    /// List all known topics.
    std::vector<TopicName> ListTopics() const;

    /// Get metadata for a specific topic (or all if empty).
    MetadataResponse GetMetadata(const TopicName& topic) const;

  private:
    /// The main request dispatcher called by TCP server.
    std::vector<uint8_t> HandleRequest(const uint8_t* data, std::size_t len);

    // Individual request handlers
    std::vector<uint8_t> HandleProduce(const uint8_t* data, std::size_t len);
    std::vector<uint8_t> HandleFetch(const uint8_t* data, std::size_t len);
    std::vector<uint8_t> HandleMetadata(const uint8_t* data, std::size_t len);
    std::vector<uint8_t> HandleCommitOffset(const uint8_t* data, std::size_t len);
    std::vector<uint8_t> HandleOffsetFetch(const uint8_t* data, std::size_t len);

    BrokerConfig config_;
    TcpServer server_;
    StateStore state_store_;
    mutable std::mutex mu_;

    // key = "topic:partition"
    std::unordered_map<std::string, std::unique_ptr<PartitionLog>> partitions_;

    // Track topic → partition count
    std::unordered_map<TopicName, int> topic_partition_counts_;
};

}  // namespace mq
