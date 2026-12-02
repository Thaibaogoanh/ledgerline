#pragma once

#include <cstddef>
#include <cstdint>

namespace mq {

uint32_t Crc32(const uint8_t* data, std::size_t len);

}  // namespace mq
