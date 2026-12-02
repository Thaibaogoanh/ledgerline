#include "producer/producer.hpp"

#include <chrono>
#include <functional>

#include "common/logger.hpp"
#include "network/protocol.hpp"

namespace mq {

Producer::Producer(ProducerConfig config) : config_(std::move(config)) {}

Producer::~Producer() {
    Close();
}

bool Producer::Connect() {
    // Parse bootstrap_servers[0] as "host:port"
    if (config_.bootstrap_servers.empty()) return false;
    const auto& addr = config_.bootstrap_servers[0];
    auto colon = addr.find(':');
    std::string host = (colon != std::string::npos) ? addr.substr(0, colon) : addr;
    int port = (colon != std::string::npos) ? std::stoi(addr.substr(colon + 1)) : 9092;

    NetInit();
    if (!client_.Connect(host, port)) {
        MQ_LOG_ERROR("Producer: failed to connect to %s:%d", host.c_str(), port);
        return false;
    }

    // Start background flush thread
    running_ = true;
    flush_thread_ = std::thread(&Producer::FlushLoop, this);

    MQ_LOG_INFO("Producer connected to %s:%d", host.c_str(), port);
    return true;
}

PartitionId Producer::ResolvePartition(const Message& msg) {
    if (msg.partition >= 0) return msg.partition;
    if (!msg.key.empty()) {
        // Hash the key to determine partition
        std::size_t h = 0;
        for (auto b : msg.key) h = h * 31 + b;
        return static_cast<PartitionId>(h % default_num_partitions_);
    }
    // Round-robin fallback
    static std::atomic<int32_t> counter{0};
    return counter++ % default_num_partitions_;
}

std::future<RecordMetadata> Producer::Send(const Message& message) {
    auto promise = std::make_shared<std::promise<RecordMetadata>>();
    auto future = promise->get_future();

    Message msg = message;
    msg.partition = ResolvePartition(msg);

    std::string key = msg.topic + ":" + std::to_string(msg.partition);

    std::lock_guard<std::mutex> lock(mu_);

    auto it = batches_.find(key);
    if (it == batches_.end()) {
        batches_.emplace(key, MessageBatch(config_.batch_size, config_.linger_ms));
        it = batches_.find(key);
    }

    if (!it->second.Add(msg)) {
        // Batch full — flush first, then add to new batch
        auto md = FlushBatch(key, it->second);
        // Re-add
        it->second.Add(msg);
    }

    // If batch is ready, flush immediately
    if (it->second.IsReady()) {
        auto md = FlushBatch(key, it->second);
        promise->set_value(md);
    } else {
        // Will be flushed by background thread or next Send
        RecordMetadata pending;
        pending.tp.topic = msg.topic;
        pending.tp.partition = msg.partition;
        pending.error = ErrorCode::Ok;
        promise->set_value(pending);
    }

    return future;
}

RecordMetadata Producer::FlushBatch(const std::string& key, MessageBatch& batch) {
    auto messages = batch.Drain();
    if (messages.empty()) return {};

    // Build ProduceRequest
    ProduceRequest req;
    req.header.api_key = ApiKey::Produce;
    req.header.correlation_id = ++next_correlation_id_;
    req.topic = messages[0].topic;
    req.partition = messages[0].partition;
    req.messages = std::move(messages);

    auto frame = SerializeProduceRequest(req);

    RecordMetadata md;
    md.tp.topic = req.topic;
    md.tp.partition = req.partition;

    if (!client_.SendFrame(frame)) {
        MQ_LOG_ERROR("Producer: send failed for %s", key.c_str());
        md.error = ErrorCode::InternalError;
        return md;
    }

    // Receive response
    std::vector<uint8_t> resp_data;
    if (!client_.RecvFrame(resp_data)) {
        MQ_LOG_ERROR("Producer: recv failed for %s", key.c_str());
        md.error = ErrorCode::Timeout;
        return md;
    }

    ProduceResponse resp;
    if (DeserializeProduceResponse(resp_data.data(), resp_data.size(), resp)) {
        md.offset = resp.base_offset;
        md.error = resp.header.error;
        MQ_LOG_DEBUG("Producer: ack offset=%lld count=%d for %s",
                     static_cast<long long>(resp.base_offset), resp.count,
                     key.c_str());
    } else {
        md.error = ErrorCode::CorruptData;
    }

    return md;
}

void Producer::Flush() {
    std::lock_guard<std::mutex> lock(mu_);
    for (auto& [key, batch] : batches_) {
        if (batch.Bytes() > 0) {
            FlushBatch(key, batch);
        }
    }
}

void Producer::FlushLoop() {
    while (running_) {
        std::this_thread::sleep_for(std::chrono::milliseconds(config_.linger_ms));
        if (!running_) break;

        std::lock_guard<std::mutex> lock(mu_);
        for (auto& [key, batch] : batches_) {
            if (batch.IsReady()) {
                FlushBatch(key, batch);
            }
        }
    }
}

void Producer::Close() {
    running_ = false;
    if (flush_thread_.joinable()) {
        flush_thread_.join();
    }
    // Flush remaining
    if (client_.IsConnected()) {
        Flush();
    }
    client_.Close();
}

}  // namespace mq
