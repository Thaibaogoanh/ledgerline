#pragma once

#include <cstddef>
#include <cstdint>
#include <vector>

#include "message/message.hpp"

namespace mq {

// Binary wire format (little-endian):
// ┌──────────────┬──────────┬───────────┬─────┬────────────┬───────┐
// │ total_size:4 │ crc32:4  │ key_len:4 │ key │ val_len:4  │ value │
// ├──────────────┼──────────┼───────────┼─────┼────────────┼───────┤
// │ topic_len:2  │ topic    │ part:4    │ off:8│ ts_ms:8   │       │
// ├──────────────┼──────────┼───────────┴─────┴────────────┘       │
// │ tag_cnt:2    │ [tag_len:2 │ tag_data ] × N                     │
// └──────────────┴────────────┘
//
// CRC32 is computed over everything AFTER the crc field.

/// Serialize a Message into a binary buffer.
/// Sets msg.size and msg.crc32 fields as a side-effect.
std::vector<uint8_t> Serialize(const Message& msg);

/// Deserialize a binary buffer into a Message.
/// Returns true on success, false on CRC mismatch or truncated data.
bool Deserialize(const uint8_t* data, std::size_t len, Message& out);

/// Convenience overload.
bool Deserialize(const std::vector<uint8_t>& data, Message& out);

/// Read the total_size field from the first 4 bytes of a buffer.
/// Useful for framing when reading from a stream/file.
/// Returns 0 if buf has fewer than 4 bytes.
uint32_t PeekRecordSize(const uint8_t* buf, std::size_t available);

}  // namespace mq
