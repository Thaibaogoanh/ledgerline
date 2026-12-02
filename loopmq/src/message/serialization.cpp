#include "message/serialization.hpp"

#include <cstring>

#include "common/crc.hpp"

namespace mq {

// ---------- helpers: little-endian encode/decode ----------

namespace {

void PutU16(std::vector<uint8_t>& buf, uint16_t v) {
    buf.push_back(static_cast<uint8_t>(v & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 8) & 0xFF));
}

void PutU32(std::vector<uint8_t>& buf, uint32_t v) {
    buf.push_back(static_cast<uint8_t>(v & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 8) & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 16) & 0xFF));
    buf.push_back(static_cast<uint8_t>((v >> 24) & 0xFF));
}

void PutI64(std::vector<uint8_t>& buf, int64_t v) {
    auto u = static_cast<uint64_t>(v);
    for (int i = 0; i < 8; ++i) {
        buf.push_back(static_cast<uint8_t>(u & 0xFF));
        u >>= 8;
    }
}

void PutBytes(std::vector<uint8_t>& buf, const uint8_t* data, std::size_t len) {
    buf.insert(buf.end(), data, data + len);
}

uint16_t GetU16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}

uint32_t GetU32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) |
           (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) |
           (static_cast<uint32_t>(p[3]) << 24);
}

int64_t GetI64(const uint8_t* p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; --i) {
        v = (v << 8) | p[i];
    }
    return static_cast<int64_t>(v);
}

int32_t GetI32(const uint8_t* p) {
    return static_cast<int32_t>(GetU32(p));
}

}  // anonymous namespace

// ---------- Serialize ----------

std::vector<uint8_t> Serialize(const Message& msg) {
    // We build the payload first (everything after crc), then prepend size+crc.
    std::vector<uint8_t> payload;
    payload.reserve(64 + msg.key.size() + msg.value.size() + msg.topic.size());

    // key
    PutU32(payload, static_cast<uint32_t>(msg.key.size()));
    PutBytes(payload, msg.key.data(), msg.key.size());

    // value
    PutU32(payload, static_cast<uint32_t>(msg.value.size()));
    PutBytes(payload, msg.value.data(), msg.value.size());

    // topic
    auto topic_len = static_cast<uint16_t>(msg.topic.size());
    PutU16(payload, topic_len);
    PutBytes(payload, reinterpret_cast<const uint8_t*>(msg.topic.data()),
             msg.topic.size());

    // partition (4B), offset (8B), timestamp (8B)
    PutU32(payload, static_cast<uint32_t>(msg.partition));
    PutI64(payload, msg.offset);
    PutI64(payload, msg.timestamp_ms);

    // tags
    auto tag_count = static_cast<uint16_t>(msg.tags.size());
    PutU16(payload, tag_count);
    for (const auto& tag : msg.tags) {
        auto tlen = static_cast<uint16_t>(tag.size());
        PutU16(payload, tlen);
        PutBytes(payload, reinterpret_cast<const uint8_t*>(tag.data()),
                 tag.size());
    }

    // Compute CRC32 over the payload
    uint32_t crc = Crc32(payload.data(), payload.size());

    // Build final buffer: [total_size:4][crc:4][payload...]
    // total_size = 4 (crc) + payload.size()
    uint32_t total_size = static_cast<uint32_t>(4 + payload.size());

    std::vector<uint8_t> result;
    result.reserve(4 + total_size);

    PutU32(result, total_size);
    PutU32(result, crc);
    result.insert(result.end(), payload.begin(), payload.end());

    return result;
}

// ---------- Deserialize ----------

bool Deserialize(const uint8_t* data, std::size_t len, Message& out) {
    // Minimum: total_size(4) + crc(4) + key_len(4) + val_len(4) +
    //          topic_len(2) + part(4) + off(8) + ts(8) + tag_cnt(2) = 40
    if (len < 40) return false;

    std::size_t pos = 0;

    // total_size
    uint32_t total_size = GetU32(data + pos);
    pos += 4;

    if (4 + total_size > len) return false;  // not enough data

    // crc
    uint32_t stored_crc = GetU32(data + pos);
    pos += 4;

    // Verify CRC over payload (everything after crc field)
    const uint8_t* payload_start = data + 8;  // after total_size + crc
    std::size_t payload_len = total_size - 4;  // total_size includes crc(4)+payload
    uint32_t computed_crc = Crc32(payload_start, payload_len);
    if (computed_crc != stored_crc) return false;

    // key
    if (pos + 4 > len) return false;
    uint32_t key_len = GetU32(data + pos);
    pos += 4;
    if (pos + key_len > len) return false;
    out.key.assign(data + pos, data + pos + key_len);
    pos += key_len;

    // value
    if (pos + 4 > len) return false;
    uint32_t val_len = GetU32(data + pos);
    pos += 4;
    if (pos + val_len > len) return false;
    out.value.assign(data + pos, data + pos + val_len);
    pos += val_len;

    // topic
    if (pos + 2 > len) return false;
    uint16_t topic_len = GetU16(data + pos);
    pos += 2;
    if (pos + topic_len > len) return false;
    out.topic.assign(reinterpret_cast<const char*>(data + pos), topic_len);
    pos += topic_len;

    // partition
    if (pos + 4 > len) return false;
    out.partition = GetI32(data + pos);
    pos += 4;

    // offset
    if (pos + 8 > len) return false;
    out.offset = GetI64(data + pos);
    pos += 8;

    // timestamp
    if (pos + 8 > len) return false;
    out.timestamp_ms = GetI64(data + pos);
    pos += 8;

    // tags
    if (pos + 2 > len) return false;
    uint16_t tag_count = GetU16(data + pos);
    pos += 2;
    out.tags.clear();
    out.tags.reserve(tag_count);
    for (uint16_t i = 0; i < tag_count; ++i) {
        if (pos + 2 > len) return false;
        uint16_t tlen = GetU16(data + pos);
        pos += 2;
        if (pos + tlen > len) return false;
        out.tags.emplace_back(reinterpret_cast<const char*>(data + pos), tlen);
        pos += tlen;
    }

    // Fill computed fields
    out.crc32 = stored_crc;
    out.size = total_size;

    return true;
}

bool Deserialize(const std::vector<uint8_t>& data, Message& out) {
    return Deserialize(data.data(), data.size(), out);
}

uint32_t PeekRecordSize(const uint8_t* buf, std::size_t available) {
    if (available < 4) return 0;
    return GetU32(buf);
}

}  // namespace mq
