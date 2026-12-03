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

    // With EveryAppend: true = group commit (the storage thread fsyncs once
    // for every Produce that arrived meanwhile, the ACKs leave after that
    // fsync); false = fsync inline on the event loop for each request (the
    // phase-3 behaviour, kept to measure what group commit buys).
    // Durability is identical: an ACK always means "on disk".
    bool group_commit = true;

    // Upper bound for a long-poll Fetch (clients may ask for less).
    int32_t max_fetch_wait_ms = 30000;

    // TEST ONLY: sleep this long before each group fsync, so tests can
    // observe the window where a record is written but not yet durable.
    int32_t debug_sync_delay_ms = 0;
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
