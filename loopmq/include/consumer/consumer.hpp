#pragma once

#include <map>
#include <mutex>
#include <vector>

#include "common/config.hpp"
#include "common/types.hpp"
#include "message/message.hpp"
#include "network/tcp.hpp"

namespace mq {

class Consumer {
  public:
    explicit Consumer(ConsumerConfig config);
    ~Consumer();

    /// Connect to the broker. Must be called before Poll.
    bool Connect();

    /// Subscribe to one or more topics.
    void Subscribe(const std::vector<TopicName>& topics);

    /// Poll for messages. Blocks up to timeout_ms.
    /// Returns messages from all subscribed topic:partition pairs.
    std::vector<Message> Poll(int32_t timeout_ms);

    /// Commit the current offsets synchronously to the broker.
    void CommitSync();

    /// Close the consumer and its connection.
    void Close();

  private:
    ConsumerConfig config_;
    TcpClient client_;
    std::vector<TopicName> subscribed_topics_;
    std::mutex mu_;
    int32_t next_correlation_id_ = 0;

    // Track current offset per topic:partition
    std::map<std::string, Offset> current_offsets_;  // "topic:partition" → offset
    int32_t default_num_partitions_ = 3;
};

}  // namespace mq
