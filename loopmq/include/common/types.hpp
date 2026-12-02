#pragma once

#include <cstdint>
#include <string>
#include <vector>

namespace mq {

using TopicName = std::string;
using ConsumerGroupId = std::string;
using PartitionId = int32_t;
using Offset = int64_t;
using TimestampMs = int64_t;

enum class AckLevel : int8_t { None = 0, Leader = 1, All = -1 };
enum class DeliverySemantics : uint8_t { AtMostOnce, AtLeastOnce, ExactlyOnce };

/// Khi nào dữ liệu đã ghi được ép xuống thiết bị lưu trữ bền (fsync).
/// - Never:       chỉ ghi vào page cache của OS; mất điện có thể mất dữ liệu đã ACK.
/// - OnFlush:     fsync khi gọi Segment::Flush() hoặc Close() (group commit theo batch).
/// - EveryAppend: fsync sau mỗi lần Append; bền nhất, chậm nhất.
enum class FsyncPolicy : uint8_t { Never, OnFlush, EveryAppend };

enum class ErrorCode : int16_t {
    Ok = 0,
    Timeout,
    NotLeader,
    TopicNotFound,
    PartitionNotFound,
    InvalidRequest,
    CorruptData,
    InternalError
};

struct TopicPartition {
    TopicName topic;
    PartitionId partition = 0;
};

struct RecordMetadata {
    TopicPartition tp;
    Offset offset = -1;
    ErrorCode error = ErrorCode::Ok;
};

}  // namespace mq
