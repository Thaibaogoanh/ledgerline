#include "network/protocol.hpp"

#include <cstring>

#include "message/serialization.hpp"

namespace mq {

// ============================================================
//  Buffer helpers (little-endian)
// ============================================================

void BufPutU16(std::vector<uint8_t>& buf, uint16_t v) {
    buf.push_back(static_cast<uint8_t>(v & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 8) & 0xFF));
}

void BufPutI16(std::vector<uint8_t>& buf, int16_t v) {
    BufPutU16(buf, static_cast<uint16_t>(v));
}

void BufPutU32(std::vector<uint8_t>& buf, uint32_t v) {
    buf.push_back(static_cast<uint8_t>(v & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 8) & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 16) & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 24) & 0xFF));
}

void BufPutI32(std::vector<uint8_t>& buf, int32_t v) {
    BufPutU32(buf, static_cast<uint32_t>(v));
}

void BufPutI64(std::vector<uint8_t>& buf, int64_t v) {
    auto u = static_cast<uint64_t>(v);
    for (int i = 0; i < 8; ++i) {
        buf.push_back(static_cast<uint8_t>(u & 0xFF));
        u >>= 8;
    }
}

void BufPutStr(std::vector<uint8_t>& buf, const std::string& s) {
    BufPutU16(buf, static_cast<uint16_t>(s.size()));
    buf.insert(buf.end(), s.begin(), s.end());
}

void BufPutBytes(std::vector<uint8_t>& buf, const std::vector<uint8_t>& data) {
    BufPutU32(buf, static_cast<uint32_t>(data.size()));
    buf.insert(buf.end(), data.begin(), data.end());
}

uint16_t BufGetU16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}

int16_t BufGetI16(const uint8_t* p) {
    return static_cast<int16_t>(BufGetU16(p));
}

uint32_t BufGetU32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) |
           (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) |
           (static_cast<uint32_t>(p[3]) << 24);
}

int32_t BufGetI32(const uint8_t* p) {
    return static_cast<int32_t>(BufGetU32(p));
}

int64_t BufGetI64(const uint8_t* p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; --i) {
        v = (v << 8) | p[i];
    }
    return static_cast<int64_t>(v);
}

std::string BufGetStr(const uint8_t* p, std::size_t& pos, std::size_t len) {
    if (pos + 2 > len) return {};
    uint16_t slen = BufGetU16(p + pos);
    pos += 2;
    if (pos + slen > len) return {};
    std::string s(reinterpret_cast<const char*>(p + pos), slen);
    pos += slen;
    return s;
}

// ============================================================
//  Framing: [total_len:4][payload...]
// ============================================================

std::vector<uint8_t> FrameMessage(const std::vector<uint8_t>& payload) {
    std::vector<uint8_t> framed;
    framed.reserve(4 + payload.size());
    BufPutU32(framed, static_cast<uint32_t>(payload.size()));
    framed.insert(framed.end(), payload.begin(), payload.end());
    return framed;
}

// ============================================================
//  Header serialization helpers
// ============================================================

static void WriteHeader(std::vector<uint8_t>& buf, const RequestHeader& h) {
    BufPutI16(buf, static_cast<int16_t>(h.api_key));
    BufPutI16(buf, h.version);
    BufPutI32(buf, h.correlation_id);
}

static void WriteRespHeader(std::vector<uint8_t>& buf, const ResponseHeader& h) {
    BufPutI32(buf, h.correlation_id);
    BufPutI16(buf, static_cast<int16_t>(h.error));
}

// ============================================================
//  Request Serialization
// ============================================================

std::vector<uint8_t> SerializeProduceRequest(const ProduceRequest& req) {
    std::vector<uint8_t> payload;
    payload.reserve(256);
    WriteHeader(payload, req.header);
    BufPutStr(payload, req.topic);
    BufPutI32(payload, req.partition);
    BufPutI32(payload, static_cast<int32_t>(req.messages.size()));
    for (const auto& msg : req.messages) {
        auto serialized = Serialize(msg);
        BufPutBytes(payload, serialized);
    }
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeFetchRequest(const FetchRequest& req) {
    std::vector<uint8_t> payload;
    payload.reserve(64);
    WriteHeader(payload, req.header);
    BufPutStr(payload, req.topic);
    BufPutI32(payload, req.partition);
    BufPutI64(payload, req.offset);
    BufPutI32(payload, req.max_records);
    if (req.header.version >= kFetchVersionLongPoll) {
        BufPutI32(payload, req.max_wait_ms);
    }
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeMetadataRequest(const MetadataRequest& req) {
    std::vector<uint8_t> payload;
    payload.reserve(32);
    WriteHeader(payload, req.header);
    BufPutStr(payload, req.topic);
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeCommitOffsetRequest(const CommitOffsetRequest& req) {
    std::vector<uint8_t> payload;
    payload.reserve(64);
    WriteHeader(payload, req.header);
    BufPutStr(payload, req.group_id);
    BufPutStr(payload, req.topic);
    BufPutI32(payload, req.partition);
    BufPutI64(payload, req.offset);
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeOffsetFetchRequest(const OffsetFetchRequest& req) {
    std::vector<uint8_t> payload;
    payload.reserve(64);
    WriteHeader(payload, req.header);
    BufPutStr(payload, req.group_id);
    BufPutStr(payload, req.topic);
    BufPutI32(payload, req.partition);
    return FrameMessage(payload);
}

// ============================================================
//  Response Serialization
// ============================================================

std::vector<uint8_t> SerializeErrorResponse(int32_t correlation_id, ErrorCode error) {
    std::vector<uint8_t> payload;
    ResponseHeader h;
    h.correlation_id = correlation_id;
    h.error = error;
    WriteRespHeader(payload, h);
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeOffsetFetchResponse(const OffsetFetchResponse& resp) {
    std::vector<uint8_t> payload;
    WriteRespHeader(payload, resp.header);
    BufPutI64(payload, resp.offset);
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeProduceResponse(const ProduceResponse& resp) {
    std::vector<uint8_t> payload;
    WriteRespHeader(payload, resp.header);
    BufPutI64(payload, resp.base_offset);
    BufPutI32(payload, resp.count);
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeFetchResponse(const FetchResponse& resp) {
    std::vector<uint8_t> payload;
    payload.reserve(256);
    WriteRespHeader(payload, resp.header);
    BufPutI32(payload, static_cast<int32_t>(resp.messages.size()));
    for (const auto& msg : resp.messages) {
        auto serialized = Serialize(msg);
        BufPutBytes(payload, serialized);
    }
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeMetadataResponse(const MetadataResponse& resp) {
    std::vector<uint8_t> payload;
    payload.reserve(128);
    WriteRespHeader(payload, resp.header);
    BufPutI32(payload, static_cast<int32_t>(resp.topics.size()));
    for (const auto& t : resp.topics) {
        BufPutStr(payload, t.name);
        BufPutI32(payload, static_cast<int32_t>(t.partitions.size()));
        for (const auto& p : t.partitions) {
            BufPutI32(payload, p.id);
            BufPutI64(payload, p.next_offset);
        }
    }
    return FrameMessage(payload);
}

std::vector<uint8_t> SerializeCommitOffsetResponse(const CommitOffsetResponse& resp) {
    std::vector<uint8_t> payload;
    WriteRespHeader(payload, resp.header);
    return FrameMessage(payload);
}

// ============================================================
//  Request Deserialization
// ============================================================

bool DeserializeRequestHeader(const uint8_t* data, std::size_t len,
                               RequestHeader& out, std::size_t& pos) {
    if (pos + 8 > len) return false;
    out.api_key = static_cast<ApiKey>(BufGetI16(data + pos)); pos += 2;
    out.version = BufGetI16(data + pos); pos += 2;
    out.correlation_id = BufGetI32(data + pos); pos += 4;
    return true;
}

bool DeserializeProduceRequest(const uint8_t* data, std::size_t len,
                                ProduceRequest& out) {
    std::size_t pos = 0;
    if (!DeserializeRequestHeader(data, len, out.header, pos)) return false;
    out.topic = BufGetStr(data, pos, len);
    if (pos + 4 > len) return false;
    out.partition = BufGetI32(data + pos); pos += 4;
    if (pos + 4 > len) return false;
    int32_t count = BufGetI32(data + pos); pos += 4;
    out.messages.clear();
    out.messages.reserve(count);
    for (int32_t i = 0; i < count; ++i) {
        // Read bytes: [byte_len:4][serialized_message...]
        if (pos + 4 > len) return false;
        uint32_t msg_len = BufGetU32(data + pos); pos += 4;
        if (pos + msg_len > len) return false;
        Message msg;
        if (!Deserialize(data + pos, msg_len, msg)) return false;
        out.messages.push_back(std::move(msg));
        pos += msg_len;
    }
    return true;
}

bool DeserializeFetchRequest(const uint8_t* data, std::size_t len,
                              FetchRequest& out) {
    std::size_t pos = 0;
    if (!DeserializeRequestHeader(data, len, out.header, pos)) return false;
    out.topic = BufGetStr(data, pos, len);
    if (pos + 4 > len) return false;
    out.partition = BufGetI32(data + pos); pos += 4;
    if (pos + 8 > len) return false;
    out.offset = BufGetI64(data + pos); pos += 8;
    if (pos + 4 > len) return false;
    out.max_records = BufGetI32(data + pos); pos += 4;
    out.max_wait_ms = 0;
    if (out.header.version >= kFetchVersionLongPoll) {
        if (pos + 4 > len) return false;
        out.max_wait_ms = BufGetI32(data + pos); pos += 4;
    }
    return true;
}

bool DeserializeMetadataRequest(const uint8_t* data, std::size_t len,
                                 MetadataRequest& out) {
    std::size_t pos = 0;
    if (!DeserializeRequestHeader(data, len, out.header, pos)) return false;
    out.topic = BufGetStr(data, pos, len);
    return true;
}

bool DeserializeOffsetFetchRequest(const uint8_t* data, std::size_t len,
                                    OffsetFetchRequest& out) {
    std::size_t pos = 0;
    if (!DeserializeRequestHeader(data, len, out.header, pos)) return false;
    out.group_id = BufGetStr(data, pos, len);
    out.topic = BufGetStr(data, pos, len);
    if (pos + 4 > len) return false;
    out.partition = BufGetI32(data + pos); pos += 4;
    return true;
}

bool DeserializeCommitOffsetRequest(const uint8_t* data, std::size_t len,
                                     CommitOffsetRequest& out) {
    std::size_t pos = 0;
    if (!DeserializeRequestHeader(data, len, out.header, pos)) return false;
    out.group_id = BufGetStr(data, pos, len);
    out.topic = BufGetStr(data, pos, len);
    if (pos + 4 > len) return false;
    out.partition = BufGetI32(data + pos); pos += 4;
    if (pos + 8 > len) return false;
    out.offset = BufGetI64(data + pos); pos += 8;
    return true;
}

// ============================================================
//  Response Deserialization
// ============================================================

static bool ReadRespHeader(const uint8_t* data, std::size_t len,
                            ResponseHeader& out, std::size_t& pos) {
    if (pos + 6 > len) return false;
    out.correlation_id = BufGetI32(data + pos); pos += 4;
    out.error = static_cast<ErrorCode>(BufGetI16(data + pos)); pos += 2;
    return true;
}

bool DeserializeProduceResponse(const uint8_t* data, std::size_t len,
                                 ProduceResponse& out) {
    std::size_t pos = 0;
    if (!ReadRespHeader(data, len, out.header, pos)) return false;
    if (pos + 12 > len) return false;
    out.base_offset = BufGetI64(data + pos); pos += 8;
    out.count = BufGetI32(data + pos); pos += 4;
    return true;
}

bool DeserializeFetchResponse(const uint8_t* data, std::size_t len,
                               FetchResponse& out) {
    std::size_t pos = 0;
    if (!ReadRespHeader(data, len, out.header, pos)) return false;
    if (pos + 4 > len) return false;
    int32_t count = BufGetI32(data + pos); pos += 4;
    out.messages.clear();
    out.messages.reserve(count);
    for (int32_t i = 0; i < count; ++i) {
        if (pos + 4 > len) return false;
        uint32_t msg_len = BufGetU32(data + pos); pos += 4;
        if (pos + msg_len > len) return false;
        Message msg;
        if (!Deserialize(data + pos, msg_len, msg)) return false;
        out.messages.push_back(std::move(msg));
        pos += msg_len;
    }
    return true;
}

bool DeserializeMetadataResponse(const uint8_t* data, std::size_t len,
                                  MetadataResponse& out) {
    std::size_t pos = 0;
    if (!ReadRespHeader(data, len, out.header, pos)) return false;
    if (pos + 4 > len) return false;
    int32_t topic_count = BufGetI32(data + pos); pos += 4;
    out.topics.clear();
    for (int32_t t = 0; t < topic_count; ++t) {
        TopicInfo ti;
        ti.name = BufGetStr(data, pos, len);
        if (pos + 4 > len) return false;
        int32_t part_count = BufGetI32(data + pos); pos += 4;
        for (int32_t p = 0; p < part_count; ++p) {
            if (pos + 12 > len) return false;
            PartitionInfo pi;
            pi.id = BufGetI32(data + pos); pos += 4;
            pi.next_offset = BufGetI64(data + pos); pos += 8;
            ti.partitions.push_back(pi);
        }
        out.topics.push_back(std::move(ti));
    }
    return true;
}

bool DeserializeCommitOffsetResponse(const uint8_t* data, std::size_t len,
                                      CommitOffsetResponse& out) {
    std::size_t pos = 0;
    return ReadRespHeader(data, len, out.header, pos);
}

bool DeserializeOffsetFetchResponse(const uint8_t* data, std::size_t len,
                                     OffsetFetchResponse& out) {
    std::size_t pos = 0;
    if (!ReadRespHeader(data, len, out.header, pos)) return false;
    if (pos + 8 > len) return false;
    out.offset = BufGetI64(data + pos);
    return true;
}

}  // namespace mq
