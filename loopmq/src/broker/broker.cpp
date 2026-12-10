#include "broker/broker.hpp"

#include <algorithm>
#include <chrono>

#include "common/logger.hpp"
#include "message/serialization.hpp"

namespace mq {

namespace {

// How the SEGMENTS of a partition sync, given the broker's policy.
// With group commit the segment itself never fsyncs on Append: the storage
// thread does it for the whole partition via PartitionLog::Sync().
FsyncPolicy SegmentPolicy(const BrokerConfig& c) {
    if (c.fsync_policy == FsyncPolicy::EveryAppend && c.group_commit) {
        return FsyncPolicy::OnFlush;
    }
    return c.fsync_policy;
}

// True when a Produce may only be ACKed (and its records shown to consumers)
// after the storage thread's fsync.
bool AckAfterGroupSync(const BrokerConfig& c) {
    return c.fsync_policy == FsyncPolicy::EveryAppend && c.group_commit;
}

/// Names come from the network. A topic becomes a directory name, so only
/// Kafka's characters are allowed: no separators, no "..", no drive letters.
bool ValidPartition(const TopicName& topic, PartitionId partition) {
    return partition >= 0 && !topic.empty() && topic.size() <= 249 && topic != "." && topic != ".." &&
           std::all_of(topic.begin(), topic.end(), [](char c) {
               return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') ||
                      c == '.' || c == '_' || c == '-';
           });
}

/// A group is one field of a line in offsets.dat: no control characters.
bool ValidGroup(const ConsumerGroupId& group) {
    return !group.empty() && std::all_of(group.begin(), group.end(), [](char c) {
        return static_cast<unsigned char>(c) >= 0x20 && c != 0x7F;
    });
}

std::vector<uint8_t> ProduceError(int32_t corr, ErrorCode e) {
    ProduceResponse resp;
    resp.header.correlation_id = corr;
    resp.header.error = e;
    return SerializeProduceResponse(resp);
}

}  // namespace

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
    bool ok = server_.Start(config_.host, config_.port,
                            [this](ConnId conn, std::vector<uint8_t>&& payload) {
                                OnRequest(conn, std::move(payload));
                            });
    if (!ok) {
        MQ_LOG_ERROR("Failed to start TCP server");
        NetCleanup();
        return false;
    }
    {
        std::lock_guard<std::mutex> lock(st_mu_);
        st_stop_ = false;
    }
    storage_thread_ = std::thread(&Broker::StorageLoop, this);
    started_ = true;
    return true;
}

void Broker::Stop() {
    if (!started_) return;
    started_ = false;
    // Loop first: once it is joined nobody queues storage work any more and
    // every Post() from the storage thread is dropped.
    server_.Stop();
    {
        std::lock_guard<std::mutex> lock(st_mu_);
        st_stop_ = true;
    }
    st_cv_.notify_all();
    if (storage_thread_.joinable()) storage_thread_.join();
    NetCleanup();
    MQ_LOG_INFO("Broker %d stopped", config_.broker_id);
}

bool Broker::IsRunning() const {
    return server_.IsRunning();
}

Broker::Stats Broker::GetStats() const {
    Stats s;
    s.produce_requests = stat_produce_.load();
    s.commit_requests = stat_commits_.load();
    s.fetch_parked = stat_parked_.load();
    s.fetch_woken = stat_woken_.load();
    s.fetch_timed_out = stat_timed_out_.load();
    s.offset_file_writes = state_store_.FlushCount();
    s.io_backend = TcpServer::Backend();
    std::lock_guard<std::mutex> lock(mu_);
    for (const auto& [key, p] : partitions_) s.partition_fsyncs += p->log->SyncCalls();
    return s;
}

// ============================================================
//  Topic Management
// ============================================================

void Broker::CreateTopic(const TopicName& name, int num_partitions) {
    {
        std::lock_guard<std::mutex> lock(mu_);
        if (topic_partition_counts_.count(name)) {
            MQ_LOG_WARN("Topic '%s' already exists", name.c_str());
            return;
        }
    }
    for (int i = 0; i < num_partitions; ++i) GetOrCreate(name, i);
    MQ_LOG_INFO("Created topic '%s' with %d partitions", name.c_str(), num_partitions);
}

Broker::Partition* Broker::GetOrCreate(const TopicName& topic, PartitionId partition) {
    std::lock_guard<std::mutex> lock(mu_);
    const std::string key = topic + ":" + std::to_string(partition);
    auto it = partitions_.find(key);
    if (it != partitions_.end()) return it->second.get();

    auto p = std::make_unique<Partition>();
    p->log = std::make_unique<PartitionLog>(topic, partition, config_.data_dir,
                                            config_.segment_max_bytes,
                                            SegmentPolicy(config_));
    // Whatever recovery found on disk, and made durable, is readable.
    p->visible_end = p->log->DurableEnd();
    auto* ptr = p.get();
    partitions_[key] = std::move(p);
    int& count = topic_partition_counts_[topic];
    if (partition >= count) count = partition + 1;
    return ptr;
}

PartitionLog* Broker::GetOrCreatePartition(const TopicName& topic,
                                            PartitionId partition) {
    return GetOrCreate(topic, partition)->log.get();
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
            auto it = partitions_.find(t + ":" + std::to_string(i));
            if (it != partitions_.end()) pi.next_offset = it->second->log->NextOffset();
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
//  Request dispatch (loop thread)
// ============================================================

void Broker::OnRequest(ConnId conn, std::vector<uint8_t>&& payload) {
    const uint8_t* data = payload.data();
    const std::size_t len = payload.size();
    if (len < 8) {
        MQ_LOG_ERROR("Request too short: %zu bytes", len);
        server_.Respond(conn, SerializeErrorResponse(0, ErrorCode::InvalidRequest));
        return;
    }
    switch (static_cast<ApiKey>(BufGetI16(data))) {
        case ApiKey::Produce:
            return HandleProduce(conn, data, len);
        case ApiKey::Fetch:
            return HandleFetch(conn, data, len);
        case ApiKey::Metadata:
            return HandleMetadata(conn, data, len);
        case ApiKey::CommitOffset:
            return HandleCommitOffset(conn, data, len);
        case ApiKey::OffsetFetch:
            return HandleOffsetFetch(conn, data, len);
        default:
            // Answer instead of staying silent: a client blocked in recv()
            // waiting for this correlation id would otherwise hang forever.
            MQ_LOG_ERROR("Unknown api_key: %d", static_cast<int>(BufGetI16(data)));
            server_.Respond(conn, SerializeErrorResponse(BufGetI32(data + 4),
                                                         ErrorCode::InvalidRequest));
    }
}

// ---------------------------------------------------------------- Produce

void Broker::HandleProduce(ConnId conn, const uint8_t* data, std::size_t len) {
    stat_produce_.fetch_add(1, std::memory_order_relaxed);
    const int32_t corr = BufGetI32(data + 4);
    ProduceRequest req;
    if (!DeserializeProduceRequest(data, len, req) || !ValidPartition(req.topic, req.partition)) {
        MQ_LOG_ERROR("Invalid ProduceRequest");
        server_.Respond(conn, ProduceError(corr, ErrorCode::InvalidRequest));
        return;
    }

    Partition* p = GetOrCreate(req.topic, req.partition);
    const int count = static_cast<int>(req.messages.size());
    ProduceResponse resp;
    resp.header.correlation_id = corr;
    resp.count = count;
    if (count == 0) {
        server_.Respond(conn, SerializeProduceResponse(resp));
        return;
    }

    // write() into the page cache: microseconds, no disk wait. Offsets
    // base..base+count-1 are contiguous (one lock for the whole batch).
    const Offset base = p->log->AppendBatch(req.messages);
    if (base < 0) {
        server_.Respond(conn, ProduceError(corr, ErrorCode::InternalError));
        return;
    }
    resp.base_offset = base;
    auto bytes = SerializeProduceResponse(resp);

    if (AckAfterGroupSync(config_)) {
        // Not durable yet: park the ACK until the storage thread's fsync
        // covers base + count - 1. Producers that arrive while that fsync
        // runs pile up here and share the NEXT fsync: group commit.
        p->acks.push_back({conn, corr, base + count - 1, std::move(bytes)});
        RequestSync(p);
        return;
    }

    // "every" without group commit: Segment::Append already fsynced inline.
    // "flush" / "never": ACK now; with "flush" the storage thread syncs soon.
    p->visible_end = p->log->NextOffset();
    server_.Respond(conn, std::move(bytes));
    WakeWaiters(p);
    if (config_.fsync_policy == FsyncPolicy::OnFlush) RequestSync(p);
}

void Broker::RequestSync(Partition* p) {
    if (p->sync_queued) return;  // the queued sync will cover the new records
    p->sync_queued = true;
    {
        std::lock_guard<std::mutex> lock(st_mu_);
        st_dirty_.push_back(p);
    }
    st_cv_.notify_one();
}

void Broker::OnSynced(const std::vector<SyncOutcome>& outcomes) {
    for (const auto& o : outcomes) {
        Partition* p = o.part;
        p->sync_queued = false;
        if (!o.result.ok) {
            // Never ACK what is not on disk. The partition refuses writes
            // from now on (PartitionLog::Sync marked it failed).
            while (!p->acks.empty()) {
                PendingAck a = std::move(p->acks.front());
                p->acks.pop_front();
                server_.Respond(a.conn, ProduceError(a.correlation_id, ErrorCode::InternalError));
            }
            continue;
        }
        if (o.result.durable_end > p->visible_end) p->visible_end = o.result.durable_end;
        // Move each ACK out BEFORE Respond: Respond may run the connection's
        // next request inline, which can push a new ACK onto this deque.
        while (!p->acks.empty() && p->acks.front().last_offset < p->visible_end) {
            PendingAck a = std::move(p->acks.front());
            p->acks.pop_front();
            server_.Respond(a.conn, std::move(a.response));
        }
        WakeWaiters(p);
        // Records appended after the fsync started: one more round.
        if (!p->acks.empty()) RequestSync(p);
    }
}

// ------------------------------------------------------------------ Fetch

std::vector<uint8_t> Broker::FetchNow(const FetchRequest& req, Partition* p) {
    FetchResponse resp;
    resp.header.correlation_id = req.header.correlation_id;
    resp.messages = p->log->Fetch(req.offset, static_cast<std::size_t>(req.max_records),
                                  p->visible_end);
    return SerializeFetchResponse(resp);
}

void Broker::HandleFetch(ConnId conn, const uint8_t* data, std::size_t len) {
    FetchRequest req;
    if (!DeserializeFetchRequest(data, len, req) || req.offset < 0 ||
        req.max_records < 0 || req.max_wait_ms < 0 ||
        !ValidPartition(req.topic, req.partition)) {
        MQ_LOG_ERROR("Invalid FetchRequest");
        FetchResponse resp;
        resp.header.correlation_id = BufGetI32(data + 4);
        resp.header.error = ErrorCode::InvalidRequest;
        server_.Respond(conn, SerializeFetchResponse(resp));
        return;
    }

    Partition* p = GetOrCreate(req.topic, req.partition);
    const int32_t wait = std::min(req.max_wait_ms, config_.max_fetch_wait_ms);
    if (req.offset < p->visible_end || wait <= 0 || req.max_records == 0) {
        server_.Respond(conn, FetchNow(req, p));
        return;
    }

    // Long-poll: nothing to read yet. Park the request: an entry in a map and
    // a timer, no thread. WakeWaiters answers it when visible_end moves past
    // req.offset; OnFetchTimeout answers it (empty) at the deadline.
    const uint64_t id = ++next_waiter_id_;
    TimerId timer = server_.AddTimer(wait, [this, id] { OnFetchTimeout(id); });
    waiters_.emplace(id, Waiter{conn, req, p, timer});
    p->waiters.push_back(id);
    stat_parked_.fetch_add(1, std::memory_order_relaxed);
}

void Broker::WakeWaiters(Partition* p) {
    if (p->waiters.empty()) return;
    // Take the list first: Respond may run another request inline that parks
    // a NEW waiter on this partition (it lands in p->waiters, not in `ids`).
    std::vector<uint64_t> ids;
    ids.swap(p->waiters);
    std::vector<uint64_t> keep;
    for (uint64_t id : ids) {
        auto it = waiters_.find(id);
        if (it == waiters_.end()) continue;
        if (it->second.req.offset >= p->visible_end) {
            keep.push_back(id);
            continue;
        }
        Waiter w = std::move(it->second);
        waiters_.erase(it);
        server_.CancelTimer(w.timer);
        stat_woken_.fetch_add(1, std::memory_order_relaxed);
        server_.Respond(w.conn, FetchNow(w.req, p));
    }
    p->waiters.insert(p->waiters.end(), keep.begin(), keep.end());
}

void Broker::OnFetchTimeout(uint64_t waiter_id) {
    auto it = waiters_.find(waiter_id);
    if (it == waiters_.end()) return;
    Waiter w = std::move(it->second);
    waiters_.erase(it);
    auto& list = w.part->waiters;
    list.erase(std::remove(list.begin(), list.end(), waiter_id), list.end());
    stat_timed_out_.fetch_add(1, std::memory_order_relaxed);
    server_.Respond(w.conn, FetchNow(w.req, w.part));  // normally empty
}

// ------------------------------------------------------- Metadata, offsets

void Broker::HandleMetadata(ConnId conn, const uint8_t* data, std::size_t len) {
    MetadataRequest req;
    if (!DeserializeMetadataRequest(data, len, req)) {
        MetadataResponse resp;
        resp.header.correlation_id = BufGetI32(data + 4);
        resp.header.error = ErrorCode::InvalidRequest;
        server_.Respond(conn, SerializeMetadataResponse(resp));
        return;
    }
    auto resp = GetMetadata(req.topic);
    resp.header.correlation_id = req.header.correlation_id;
    server_.Respond(conn, SerializeMetadataResponse(resp));
}

void Broker::HandleCommitOffset(ConnId conn, const uint8_t* data, std::size_t len) {
    CommitOffsetRequest req;
    if (!DeserializeCommitOffsetRequest(data, len, req) || !ValidGroup(req.group_id) ||
        !ValidPartition(req.topic, req.partition)) {
        CommitOffsetResponse resp;
        resp.header.correlation_id = BufGetI32(data + 4);
        resp.header.error = ErrorCode::InvalidRequest;
        server_.Respond(conn, SerializeCommitOffsetResponse(resp));
        return;
    }
    stat_commits_.fetch_add(1, std::memory_order_relaxed);
    // The offsets file is rewritten + fsynced: that is storage-thread work.
    // Commits arriving meanwhile share the next write (group commit again).
    {
        std::lock_guard<std::mutex> lock(st_mu_);
        st_commits_.push_back({conn, req.header.correlation_id,
                               {req.group_id, req.topic, req.partition, req.offset}});
    }
    st_cv_.notify_one();
}

void Broker::OnCommitsDone(const std::vector<PendingCommit>& commits, bool ok) {
    for (const auto& c : commits) {
        CommitOffsetResponse resp;
        resp.header.correlation_id = c.correlation_id;
        // Never report OK for a commit that is not on disk.
        resp.header.error = ok ? ErrorCode::Ok : ErrorCode::InternalError;
        server_.Respond(c.conn, SerializeCommitOffsetResponse(resp));
    }
}

void Broker::HandleOffsetFetch(ConnId conn, const uint8_t* data, std::size_t len) {
    OffsetFetchRequest req;
    OffsetFetchResponse resp;
    if (!DeserializeOffsetFetchRequest(data, len, req)) {
        resp.header.correlation_id = BufGetI32(data + 4);
        resp.header.error = ErrorCode::InvalidRequest;
        server_.Respond(conn, SerializeOffsetFetchResponse(resp));
        return;
    }
    resp.header.correlation_id = req.header.correlation_id;
    // In-memory read; StateStore never holds this lock across disk I/O.
    resp.offset = state_store_.LoadOffset(req.group_id, req.topic, req.partition);
    server_.Respond(conn, SerializeOffsetFetchResponse(resp));
}

// ============================================================
//  Storage thread
// ============================================================

void Broker::StorageLoop() {
    for (;;) {
        std::vector<Partition*> dirty;
        std::vector<PendingCommit> commits;
        {
            std::unique_lock<std::mutex> lock(st_mu_);
            st_cv_.wait(lock, [&] {
                return st_stop_ || !st_dirty_.empty() || !st_commits_.empty();
            });
            if (st_stop_) return;
            // Everything queued since the last round goes into THIS round.
            dirty.swap(st_dirty_);
            commits.swap(st_commits_);
        }

        if (!dirty.empty()) {
            if (config_.debug_sync_delay_ms > 0) {
                std::this_thread::sleep_for(
                    std::chrono::milliseconds(config_.debug_sync_delay_ms));
            }
            std::vector<SyncOutcome> outcomes;
            outcomes.reserve(dirty.size());
            for (Partition* p : dirty) outcomes.push_back({p, p->log->Sync()});
            server_.Post([this, outcomes = std::move(outcomes)] { OnSynced(outcomes); });
        }

        if (!commits.empty()) {
            std::vector<StateStore::Entry> entries;
            entries.reserve(commits.size());
            for (const auto& c : commits) entries.push_back(c.entry);
            const bool ok = state_store_.SaveOffsets(entries);
            server_.Post([this, commits = std::move(commits), ok] { OnCommitsDone(commits, ok); });
        }
    }
}

}  // namespace mq
