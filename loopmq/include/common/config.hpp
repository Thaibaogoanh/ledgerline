#pragma once

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

#include "common/types.hpp"

namespace mq {

struct BrokerConfig {
    int32_t broker_id = 1;
    std::string host = "127.0.0.1";
    int32_t port = 9092;
    std::string data_dir = "data";
    std::size_t segment_max_bytes = 64 * 1024 * 1024;
    // Mặc định bền nhất: một node, chưa có replication, nên ACK phải nghĩa là đã nằm trên đĩa.
    FsyncPolicy fsync_policy = FsyncPolicy::EveryAppend;
};

struct ProducerConfig {
    std::vector<std::string> bootstrap_servers{"127.0.0.1:9092"};
    AckLevel acks = AckLevel::All;
    int32_t retries = 3;
    std::size_t batch_size = 16 * 1024;
    int32_t linger_ms = 5;
};

struct ConsumerConfig {
    std::vector<std::string> bootstrap_servers{"127.0.0.1:9092"};
    ConsumerGroupId group_id = "default-group";
    bool auto_commit = false;
    int32_t auto_commit_interval_ms = 5000;
};

}  // namespace mq
