#pragma once

#include <atomic>
#include <condition_variable>
#include <deque>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

#include "common/config.hpp"
#include "network/protocol.hpp"
#include "network/tcp.hpp"
#include "storage/partition.hpp"
#include "storage/state_store.hpp"

namespace mq {

/// The broker. Two threads (phase 4):
///
///   loop thread     TcpServer's event loop: every socket, every request
///                   handler, every response. Never waits for the disk.
///   storage thread  fsync (group commit of Produce) and the offsets file.
///                   Reports back to the loop with TcpServer::Post.
///
///   Produce ──► loop: append (write() to page cache) ──► queue ACK
///                            │ "partition dirty"
///                            ▼
///               storage: ONE fsync for everything appended so far
///                            │ Post(durable_end)
///                            ▼
///               loop: send every ACK below durable_end, wake parked Fetches
///
/// A consumer only sees offsets below the partition's visible watermark
/// (= durable end with fsync policy "every"), so it never reads a record that
/// a crash could still take back. Kafka calls this the high watermark.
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

    /// Port actually bound (config port 0 = any free port).
    int Port() const { return server_.Port(); }

    // ---- Topic management ----
    /// Create a topic with num_partitions partitions.
    void CreateTopic(const TopicName& name, int num_partitions = 1);

    /// Get or auto-create a single partition.
    PartitionLog* GetOrCreatePartition(const TopicName& topic, PartitionId partition);

    /// List all known topics.
    std::vector<TopicName> ListTopics() const;

    /// Get metadata for a specific topic (or all if empty).
    MetadataResponse GetMetadata(const TopicName& topic) const;

    struct Stats {
        uint64_t produce_requests = 0;
        uint64_t partition_fsyncs = 0;   // group commits that reached the disk
        uint64_t commit_requests = 0;
        uint64_t offset_file_writes = 0;
        uint64_t fetch_parked = 0;       // long-poll Fetches that had to wait
        uint64_t fetch_woken = 0;        // ... answered because data arrived
        uint64_t fetch_timed_out = 0;    // ... answered empty at max_wait_ms
        const char* io_backend = "";
    };
    Stats GetStats() const;

  private:
    struct PendingAck {
        ConnId conn;
        int32_t correlation_id;
        Offset last_offset;              // ACK once durable_end > last_offset
        std::vector<uint8_t> response;
    };
    struct Partition {
        std::unique_ptr<PartitionLog> log;
        // ---- loop thread only ----
        Offset visible_end = 0;          // Fetch never returns offsets >= this
        std::deque<PendingAck> acks;     // in offset order
        std::vector<uint64_t> waiters;   // parked long-poll Fetches
        bool sync_queued = false;        // already in the storage thread's list
    };
    struct Waiter {
        ConnId conn;
        FetchRequest req;
        Partition* part;
        TimerId timer;
    };
    struct PendingCommit {
        ConnId conn;
        int32_t correlation_id;
        StateStore::Entry entry;
    };
    struct SyncOutcome {
        Partition* part;
        PartitionLog::SyncResult result;
    };

    Partition* GetOrCreate(const TopicName& topic, PartitionId partition);

    /// Called by TcpServer on the loop thread for each request frame.
    void OnRequest(ConnId conn, std::vector<uint8_t>&& payload);

    void HandleProduce(ConnId conn, const uint8_t* data, std::size_t len);
    void HandleFetch(ConnId conn, const uint8_t* data, std::size_t len);
    void HandleMetadata(ConnId conn, const uint8_t* data, std::size_t len);
    void HandleCommitOffset(ConnId conn, const uint8_t* data, std::size_t len);
    void HandleOffsetFetch(ConnId conn, const uint8_t* data, std::size_t len);

    std::vector<uint8_t> FetchNow(const FetchRequest& req, Partition* p);
    void RequestSync(Partition* p);
    void OnSynced(const std::vector<SyncOutcome>& outcomes);
    void OnCommitsDone(const std::vector<PendingCommit>& commits, bool ok);
    void WakeWaiters(Partition* p);
    void OnFetchTimeout(uint64_t waiter_id);

    void StorageLoop();

    BrokerConfig config_;
    TcpServer server_;
    StateStore state_store_;

    mutable std::mutex mu_;  // guards the two maps below (structure only)
    // key = "topic:partition"
    std::unordered_map<std::string, std::unique_ptr<Partition>> partitions_;
    std::unordered_map<TopicName, int> topic_partition_counts_;

    // Loop thread only.
    std::unordered_map<uint64_t, Waiter> waiters_;
    uint64_t next_waiter_id_ = 0;

    // Storage thread work queue.
    std::thread storage_thread_;
    std::mutex st_mu_;
    std::condition_variable st_cv_;
    bool st_stop_ = false;
    std::vector<Partition*> st_dirty_;
    std::vector<PendingCommit> st_commits_;

    std::atomic<uint64_t> stat_produce_{0};
    std::atomic<uint64_t> stat_commits_{0};
    std::atomic<uint64_t> stat_parked_{0};
    std::atomic<uint64_t> stat_woken_{0};
    std::atomic<uint64_t> stat_timed_out_{0};
    bool started_ = false;
};

}  // namespace mq
