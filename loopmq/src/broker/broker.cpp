#include "broker/broker.hpp"

#include "common/logger.hpp"
#include "message/serialization.hpp"

namespace mq {

Broker::Broker(BrokerConfig config)
    : config_(std::move(config)),
      state_store_(config_.data_dir + "/offsets.dat") {}

Broker::~Broker() {
    Stop();
}

bool Broker::Start() {
    MQ_LOG_INFO("Broker %d starting on %s:%d",
                config_.broker_id, config_.host.c_str(), config_.port);

    NetInit();

    // Start TCP server with request handler
    bool ok = server_.Start(config_.host, config_.port,
                            [this](const uint8_t* data, std::size_t len) {
                                return HandleRequest(data, len);
                            });

    if (!ok) {
        MQ_LOG_ERROR("Failed to start TCP server");
    }
    return ok;
}

void Broker::Stop() {
    server_.Stop();
    NetCleanup();
    MQ_LOG_INFO("Broker %d stopped", config_.broker_id);
}

bool Broker::IsRunning() const {
    return server_.IsRunning();
}

// ============================================================
//  Topic Management
// ============================================================

void Broker::CreateTopic(const TopicName& name, int num_partitions) {
    std::lock_guard<std::mutex> lock(mu_);
    if (topic_partition_counts_.count(name)) {
        MQ_LOG_WARN("Topic '%s' already exists", name.c_str());
        return;
    }
    topic_partition_counts_[name] = num_partitions;
    for (int i = 0; i < num_partitions; ++i) {
        std::string key = name + ":" + std::to_string(i);
        partitions_[key] = std::make_unique<PartitionLog>(
            name, i, config_.data_dir, config_.segment_max_bytes,
            config_.fsync_policy);
    }
    MQ_LOG_INFO("Created topic '%s' with %d partitions", name.c_str(), num_partitions);
}

PartitionLog* Broker::GetOrCreatePartition(const TopicName& topic,
                                            PartitionId partition) {
    std::lock_guard<std::mutex> lock(mu_);
    const std::string key = topic + ":" + std::to_string(partition);
    auto it = partitions_.find(key);
    if (it == partitions_.end()) {
        auto created = std::make_unique<PartitionLog>(
            topic, partition, config_.data_dir, config_.segment_max_bytes,
            config_.fsync_policy);
        auto* ptr = created.get();
        partitions_[key] = std::move(created);
        // Track the topic
        if (topic_partition_counts_.find(topic) == topic_partition_counts_.end()) {
            topic_partition_counts_[topic] = 0;
        }
        if (partition >= topic_partition_counts_[topic]) {
            topic_partition_counts_[topic] = partition + 1;
        }
        return ptr;
    }
    return it->second.get();
}

std::vector<TopicName> Broker::ListTopics() const {
    std::lock_guard<std::mutex> lock(mu_);
    std::vector<TopicName> result;
    result.reserve(topic_partition_counts_.size());
    for (const auto& [name, _] : topic_partition_counts_) {
        result.push_back(name);
    }
    return result;
}

MetadataResponse Broker::GetMetadata(const TopicName& topic) const {
    std::lock_guard<std::mutex> lock(mu_);
    MetadataResponse resp;
    resp.header.error = ErrorCode::Ok;

    auto add_topic = [&](const TopicName& t, int count) {
        TopicInfo ti;
        ti.name = t;
        for (int i = 0; i < count; ++i) {
            PartitionInfo pi;
            pi.id = i;
            std::string key = t + ":" + std::to_string(i);
            auto it = partitions_.find(key);
            if (it != partitions_.end()) {
                // We can't easily get next_offset without breaking const,
                // so we just report the partition id.
                pi.next_offset = 0;
            }
            ti.partitions.push_back(pi);
        }
        resp.topics.push_back(std::move(ti));
    };

    if (topic.empty()) {
        for (const auto& [name, count] : topic_partition_counts_) {
            add_topic(name, count);
        }
    } else {
        auto it = topic_partition_counts_.find(topic);
        if (it != topic_partition_counts_.end()) {
            add_topic(it->first, it->second);
        } else {
            resp.header.error = ErrorCode::TopicNotFound;
        }
    }

    return resp;
}

// ============================================================
//  Request Dispatch
// ============================================================

std::vector<uint8_t> Broker::HandleRequest(const uint8_t* data, std::size_t len) {
    if (len < 8) {
        MQ_LOG_ERROR("Request too short: %zu bytes", len);
        return SerializeErrorResponse(0, ErrorCode::InvalidRequest);
    }

    // Peek at api_key (first 2 bytes)
    auto api_key = static_cast<ApiKey>(BufGetI16(data));

    switch (api_key) {
        case ApiKey::Produce:
            return HandleProduce(data, len);
        case ApiKey::Fetch:
            return HandleFetch(data, len);
        case ApiKey::Metadata:
            return HandleMetadata(data, len);
        case ApiKey::CommitOffset:
            return HandleCommitOffset(data, len);
        case ApiKey::OffsetFetch:
            return HandleOffsetFetch(data, len);
        default:
            // Answer instead of staying silent: a client blocked in recv()
            // waiting for this correlation id would otherwise hang forever.
            MQ_LOG_ERROR("Unknown api_key: %d", static_cast<int>(api_key));
            return SerializeErrorResponse(BufGetI32(data + 4), ErrorCode::InvalidRequest);
    }
}

std::vector<uint8_t> Broker::HandleProduce(const uint8_t* data, std::size_t len) {
    ProduceRequest req;
    if (!DeserializeProduceRequest(data, len, req)) {
        MQ_LOG_ERROR("Failed to deserialize ProduceRequest");
        ProduceResponse resp;
        resp.header.error = ErrorCode::InvalidRequest;
        return SerializeProduceResponse(resp);
    }

    auto* partition = GetOrCreatePartition(req.topic, req.partition);
    const int count = static_cast<int>(req.messages.size());
    // One lock for the whole batch: offsets base..base+count-1 are contiguous
    // even when other connections produce to the same partition.
    Offset base = partition->AppendBatch(req.messages);

    MQ_LOG_DEBUG("Produced %d messages to %s-%d, base_offset=%lld",
                 count, req.topic.c_str(), req.partition,
                 static_cast<long long>(base));

    ProduceResponse resp;
    resp.header.correlation_id = req.header.correlation_id;
    resp.header.error = ErrorCode::Ok;
    resp.base_offset = base;
    resp.count = count;
    return SerializeProduceResponse(resp);
}

std::vector<uint8_t> Broker::HandleFetch(const uint8_t* data, std::size_t len) {
    FetchRequest req;
    if (!DeserializeFetchRequest(data, len, req) || req.offset < 0 || req.max_records < 0) {
        MQ_LOG_ERROR("Failed to deserialize FetchRequest");
        FetchResponse resp;
        resp.header.correlation_id = req.header.correlation_id;
        resp.header.error = ErrorCode::InvalidRequest;
        return SerializeFetchResponse(resp);
    }

    auto* partition = GetOrCreatePartition(req.topic, req.partition);
    auto messages = partition->Fetch(req.offset, static_cast<std::size_t>(req.max_records));

    MQ_LOG_DEBUG("Fetched %zu messages from %s-%d at offset %lld",
                 messages.size(), req.topic.c_str(), req.partition,
                 static_cast<long long>(req.offset));

    FetchResponse resp;
    resp.header.correlation_id = req.header.correlation_id;
    resp.header.error = ErrorCode::Ok;
    resp.messages = std::move(messages);
    return SerializeFetchResponse(resp);
}

std::vector<uint8_t> Broker::HandleMetadata(const uint8_t* data, std::size_t len) {
    MetadataRequest req;
    if (!DeserializeMetadataRequest(data, len, req)) {
        MetadataResponse resp;
        resp.header.error = ErrorCode::InvalidRequest;
        return SerializeMetadataResponse(resp);
    }

    auto resp = GetMetadata(req.topic);
    resp.header.correlation_id = req.header.correlation_id;
    return SerializeMetadataResponse(resp);
}

std::vector<uint8_t> Broker::HandleCommitOffset(const uint8_t* data, std::size_t len) {
    CommitOffsetRequest req;
    if (!DeserializeCommitOffsetRequest(data, len, req)) {
        CommitOffsetResponse resp;
        resp.header.error = ErrorCode::InvalidRequest;
        return SerializeCommitOffsetResponse(resp);
    }

    const bool durable =
        state_store_.SaveOffset(req.group_id, req.topic, req.partition, req.offset);

    MQ_LOG_DEBUG("Committed offset %lld for group=%s topic=%s partition=%d",
                 static_cast<long long>(req.offset),
                 req.group_id.c_str(), req.topic.c_str(), req.partition);

    CommitOffsetResponse resp;
    resp.header.correlation_id = req.header.correlation_id;
    // Never report OK for a commit that is not on disk.
    resp.header.error = durable ? ErrorCode::Ok : ErrorCode::InternalError;
    return SerializeCommitOffsetResponse(resp);
}

std::vector<uint8_t> Broker::HandleOffsetFetch(const uint8_t* data, std::size_t len) {
    OffsetFetchRequest req;
    if (!DeserializeOffsetFetchRequest(data, len, req)) {
        OffsetFetchResponse resp;
        resp.header.correlation_id = req.header.correlation_id;
        resp.header.error = ErrorCode::InvalidRequest;
        return SerializeOffsetFetchResponse(resp);
    }

    OffsetFetchResponse resp;
    resp.header.correlation_id = req.header.correlation_id;
    resp.header.error = ErrorCode::Ok;
    resp.offset = state_store_.LoadOffset(req.group_id, req.topic, req.partition);
    return SerializeOffsetFetchResponse(resp);
}

}  // namespace mq
