#pragma once

#include <cstdint>
#include <string>
#include <vector>

#include "common/types.hpp"

namespace mq {

struct Message {
    std::vector<uint8_t> key;
    std::vector<uint8_t> value;
    TopicName topic;
    PartitionId partition = 0;
    Offset offset = -1;
    TimestampMs timestamp_ms = 0;
    uint32_t size = 0;
    uint32_t crc32 = 0;
    std::vector<std::string> tags;
};

bool ValidateMessage(const Message& msg);

}  // namespace mq
