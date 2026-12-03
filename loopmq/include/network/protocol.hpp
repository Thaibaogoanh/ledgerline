#pragma once

#include <cstdint>
#include <string>
#include <vector>

#include "common/types.hpp"
#include "message/message.hpp"

namespace mq {

// ============================================================
//  API Keys — identifies the type of request
// ============================================================
enum class ApiKey : int16_t {
    Produce      = 0,
    Fetch        = 1,
    Metadata     = 3,
    CommitOffset = 5,
    OffsetFetch  = 9   // same number as Kafka's OffsetFetch
};

// ============================================================
//  Common Header (shared by ALL requests and responses)
// ============================================================
//  Wire format: [total_len:4][api_key:2][version:2][correlation_id:4][payload...]
//  total_len covers everything AFTER itself (api_key + version + corr_id + payload)

struct RequestHeader {
    ApiKey api_key{ApiKey::Metadata};
    int16_t version{1};
    int32_t correlation_id{0};
};

struct ResponseHeader {
    int32_t correlation_id{0};
    ErrorCode error{ErrorCode::Ok};
};

// ============================================================
//  ProduceRequest / ProduceResponse
// ============================================================
struct ProduceRequest {
    RequestHeader header;
    TopicName topic;
    PartitionId partition = 0;
    std::vector<Message> messages;  // batched messages
};

struct ProduceResponse {
    ResponseHeader header;
    Offset base_offset = -1;    // offset of the first message in the batch
    int32_t count = 0;          // how many messages were written
};

// ============================================================
//  FetchRequest / FetchResponse
// ============================================================
//  Version 1: [topic][partition i32][offset i64][max_records i32]
//  Version 2: v1 + [max_wait_ms i32]  (long-poll)
//
//  Long-poll: if nothing at `offset` is readable yet, the broker PARKS the
//  request (no thread blocks, it is an entry in a list + a timer) and answers
//  as soon as a record becomes visible, or with zero records after
//  max_wait_ms. Kafka's fetch.max.wait.ms. Without it a consumer must choose
//  between hammering the broker with empty fetches and sleeping (latency).
constexpr int16_t kFetchVersionLongPoll = 2;

struct FetchRequest {
    RequestHeader header;
    TopicName topic;
    PartitionId partition = 0;
    Offset offset = 0;           // start reading from this offset
    int32_t max_records = 100;
    int32_t max_wait_ms = 0;     // v2+: 0 = answer immediately (v1 behaviour)
};

struct FetchResponse {
    ResponseHeader header;
    std::vector<Message> messages;
};

// ============================================================
//  MetadataRequest / MetadataResponse
// ============================================================

struct PartitionInfo {
    PartitionId id = 0;
    Offset next_offset = 0;
};

struct TopicInfo {
    TopicName name;
    std::vector<PartitionInfo> partitions;
};

struct MetadataRequest {
    RequestHeader header;
    TopicName topic;  // empty = list all topics
};

struct MetadataResponse {
    ResponseHeader header;
    std::vector<TopicInfo> topics;
};

// ============================================================
//  CommitOffsetRequest / CommitOffsetResponse
// ============================================================
struct CommitOffsetRequest {
    RequestHeader header;
    ConsumerGroupId group_id;
    TopicName topic;
    PartitionId partition = 0;
    Offset offset = 0;
};

struct CommitOffsetResponse {
    ResponseHeader header;
};

// ============================================================
//  OffsetFetchRequest / OffsetFetchResponse
// ============================================================
//  A consumer that restarts asks "where did group G stop on topic T,
//  partition P?". offset = the next offset to read (what was committed),
//  or -1 if the group never committed (start from the beginning).
struct OffsetFetchRequest {
    RequestHeader header;
    ConsumerGroupId group_id;
    TopicName topic;
    PartitionId partition = 0;
};

struct OffsetFetchResponse {
    ResponseHeader header;
    Offset offset = -1;
};

// ============================================================
//  Serialization / Deserialization
// ============================================================

// -- Low-level buffer helpers (used internally and for TCP framing) --
void BufPutU16(std::vector<uint8_t>& buf, uint16_t v);
void BufPutI16(std::vector<uint8_t>& buf, int16_t v);
void BufPutU32(std::vector<uint8_t>& buf, uint32_t v);
void BufPutI32(std::vector<uint8_t>& buf, int32_t v);
void BufPutI64(std::vector<uint8_t>& buf, int64_t v);
void BufPutStr(std::vector<uint8_t>& buf, const std::string& s);
void BufPutBytes(std::vector<uint8_t>& buf, const std::vector<uint8_t>& data);

uint16_t BufGetU16(const uint8_t* p);
int16_t  BufGetI16(const uint8_t* p);
uint32_t BufGetU32(const uint8_t* p);
int32_t  BufGetI32(const uint8_t* p);
int64_t  BufGetI64(const uint8_t* p);
std::string BufGetStr(const uint8_t* p, std::size_t& pos, std::size_t len);

// -- Framed message: [total_len:4][payload...] --
// Wraps a payload with a 4-byte length prefix.
std::vector<uint8_t> FrameMessage(const std::vector<uint8_t>& payload);

// -- Request serialization --
std::vector<uint8_t> SerializeProduceRequest(const ProduceRequest& req);
std::vector<uint8_t> SerializeFetchRequest(const FetchRequest& req);
std::vector<uint8_t> SerializeMetadataRequest(const MetadataRequest& req);
std::vector<uint8_t> SerializeCommitOffsetRequest(const CommitOffsetRequest& req);
std::vector<uint8_t> SerializeOffsetFetchRequest(const OffsetFetchRequest& req);

// -- Response serialization --
std::vector<uint8_t> SerializeProduceResponse(const ProduceResponse& resp);
std::vector<uint8_t> SerializeFetchResponse(const FetchResponse& resp);
std::vector<uint8_t> SerializeMetadataResponse(const MetadataResponse& resp);
std::vector<uint8_t> SerializeCommitOffsetResponse(const CommitOffsetResponse& resp);
std::vector<uint8_t> SerializeOffsetFetchResponse(const OffsetFetchResponse& resp);

// -- Request deserialization (returns false on error) --
bool DeserializeRequestHeader(const uint8_t* data, std::size_t len,
                               RequestHeader& out, std::size_t& pos);
bool DeserializeProduceRequest(const uint8_t* data, std::size_t len,
                                ProduceRequest& out);
bool DeserializeFetchRequest(const uint8_t* data, std::size_t len,
                              FetchRequest& out);
bool DeserializeMetadataRequest(const uint8_t* data, std::size_t len,
                                 MetadataRequest& out);
bool DeserializeCommitOffsetRequest(const uint8_t* data, std::size_t len,
                                     CommitOffsetRequest& out);
bool DeserializeOffsetFetchRequest(const uint8_t* data, std::size_t len,
                                    OffsetFetchRequest& out);

// -- Response deserialization --
bool DeserializeProduceResponse(const uint8_t* data, std::size_t len,
                                 ProduceResponse& out);
bool DeserializeFetchResponse(const uint8_t* data, std::size_t len,
                               FetchResponse& out);
bool DeserializeMetadataResponse(const uint8_t* data, std::size_t len,
                                  MetadataResponse& out);
bool DeserializeCommitOffsetResponse(const uint8_t* data, std::size_t len,
                                      CommitOffsetResponse& out);
bool DeserializeOffsetFetchResponse(const uint8_t* data, std::size_t len,
                                     OffsetFetchResponse& out);

/// Error response for a request the broker cannot decode. Echoes the
/// correlation id when the header is readable so the client is not left
/// waiting for an answer that never comes.
std::vector<uint8_t> SerializeErrorResponse(int32_t correlation_id, ErrorCode error);

}  // namespace mq
