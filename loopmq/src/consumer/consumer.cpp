#include "consumer/consumer.hpp"

#include <chrono>
#include <thread>

#include "common/logger.hpp"
#include "network/protocol.hpp"

namespace mq {

Consumer::Consumer(ConsumerConfig config) : config_(std::move(config)) {}

Consumer::~Consumer() {
    Close();
}

bool Consumer::Connect() {
    if (config_.bootstrap_servers.empty()) return false;
    const auto& addr = config_.bootstrap_servers[0];
    auto colon = addr.find(':');
    std::string host = (colon != std::string::npos) ? addr.substr(0, colon) : addr;
    int port = (colon != std::string::npos) ? std::stoi(addr.substr(colon + 1)) : 9092;

    NetInit();
    if (!client_.Connect(host, port)) {
        MQ_LOG_ERROR("Consumer: failed to connect to %s:%d", host.c_str(), port);
        return false;
    }

    MQ_LOG_INFO("Consumer [%s] connected to %s:%d",
                config_.group_id.c_str(), host.c_str(), port);
    return true;
}

void Consumer::Subscribe(const std::vector<TopicName>& topics) {
    subscribed_topics_ = topics;
    // Initialize offsets for each topic:partition to 0
    for (const auto& topic : topics) {
        for (int p = 0; p < default_num_partitions_; ++p) {
            std::string key = topic + ":" + std::to_string(p);
            if (current_offsets_.find(key) == current_offsets_.end()) {
                current_offsets_[key] = 0;
            }
        }
    }
}

std::vector<Message> Consumer::Poll(int32_t timeout_ms) {
    std::vector<Message> result;

    if (!client_.IsConnected() || subscribed_topics_.empty()) {
        if (timeout_ms > 0) {
            std::this_thread::sleep_for(std::chrono::milliseconds(timeout_ms));
        }
        return result;
    }

    auto deadline = std::chrono::steady_clock::now() +
                    std::chrono::milliseconds(timeout_ms);

    // Try each topic:partition
    for (const auto& topic : subscribed_topics_) {
        for (int p = 0; p < default_num_partitions_; ++p) {
            std::string key = topic + ":" + std::to_string(p);
            Offset offset = current_offsets_[key];

            FetchRequest req;
            req.header.api_key = ApiKey::Fetch;
            req.header.correlation_id = ++next_correlation_id_;
            req.topic = topic;
            req.partition = p;
            req.offset = offset;
            req.max_records = 100;

            auto frame = SerializeFetchRequest(req);

            std::lock_guard<std::mutex> lock(mu_);

            if (!client_.SendFrame(frame)) {
                MQ_LOG_ERROR("Consumer: send FetchRequest failed");
                continue;
            }

            std::vector<uint8_t> resp_data;
            if (!client_.RecvFrame(resp_data)) {
                MQ_LOG_ERROR("Consumer: recv FetchResponse failed");
                continue;
            }

            FetchResponse resp;
            if (DeserializeFetchResponse(resp_data.data(), resp_data.size(), resp)) {
                if (resp.header.error == ErrorCode::Ok && !resp.messages.empty()) {
                    for (auto& msg : resp.messages) {
                        result.push_back(std::move(msg));
                    }
                    // Update offset to after last consumed
                    auto& last = result.back();
                    current_offsets_[key] = last.offset + 1;
                }
            }

            // Check deadline
            if (std::chrono::steady_clock::now() >= deadline) break;
        }
        if (std::chrono::steady_clock::now() >= deadline) break;
    }

    // Simple long-polling: if no results, sleep a bit
    if (result.empty() && timeout_ms > 0) {
        auto remaining = std::chrono::duration_cast<std::chrono::milliseconds>(
            deadline - std::chrono::steady_clock::now());
        if (remaining.count() > 0) {
            std::this_thread::sleep_for(
                std::min(remaining, std::chrono::milliseconds(100)));
        }
    }

    return result;
}

void Consumer::CommitSync() {
    std::lock_guard<std::mutex> lock(mu_);

    for (const auto& [key, offset] : current_offsets_) {
        // Parse key = "topic:partition"
        auto colon = key.find(':');
        if (colon == std::string::npos) continue;
        std::string topic = key.substr(0, colon);
        int partition = std::stoi(key.substr(colon + 1));

        CommitOffsetRequest req;
        req.header.api_key = ApiKey::CommitOffset;
        req.header.correlation_id = ++next_correlation_id_;
        req.group_id = config_.group_id;
        req.topic = topic;
        req.partition = partition;
        req.offset = offset;

        auto frame = SerializeCommitOffsetRequest(req);
        if (!client_.SendFrame(frame)) {
            MQ_LOG_ERROR("Consumer: send CommitOffset failed for %s", key.c_str());
            continue;
        }

        std::vector<uint8_t> resp_data;
        if (!client_.RecvFrame(resp_data)) {
            MQ_LOG_ERROR("Consumer: recv CommitOffset failed for %s", key.c_str());
            continue;
        }

        CommitOffsetResponse resp;
        if (DeserializeCommitOffsetResponse(resp_data.data(), resp_data.size(), resp)) {
            MQ_LOG_DEBUG("Consumer: committed offset %lld for %s",
                         static_cast<long long>(offset), key.c_str());
        }
    }
}

void Consumer::Close() {
    if (client_.IsConnected()) {
        CommitSync();
    }
    client_.Close();
}

}  // namespace mq
