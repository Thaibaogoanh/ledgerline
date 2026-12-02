#pragma once

#include <atomic>
#include <future>
#include <memory>
#include <mutex>
#include <thread>
#include <unordered_map>
#include <vector>

#include "common/config.hpp"
#include "common/types.hpp"
#include "message/batch.hpp"
#include "message/message.hpp"
#include "network/tcp.hpp"

namespace mq {

class Producer {
  public:
    explicit Producer(ProducerConfig config);
    ~Producer();

    /// Connect to the broker. Must be called before Send.
    bool Connect();

    /// Send a message. Batches internally, flushes when batch is ready.
    /// Returns a future with the result metadata.
    std::future<RecordMetadata> Send(const Message& message);

    /// Flush all pending batches immediately.
    void Flush();

    /// Close the producer and its connection.
    void Close();

  private:
    /// Flush a specific batch for a topic:partition.
    RecordMetadata FlushBatch(const std::string& key, MessageBatch& batch);

    /// Background thread that flushes batches on linger timeout.
    void FlushLoop();

    /// Determine the partition for a message.
    PartitionId ResolvePartition(const Message& msg);

    ProducerConfig config_;
    TcpClient client_;
    std::mutex mu_;

    // Batches per topic:partition
    std::unordered_map<std::string, MessageBatch> batches_;

    // Background flusher
    std::thread flush_thread_;
    std::atomic<bool> running_{false};
    int32_t next_correlation_id_ = 0;
    int32_t default_num_partitions_ = 3;  // assumed
};

}  // namespace mq
