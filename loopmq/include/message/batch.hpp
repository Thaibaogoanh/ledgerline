#pragma once

#include <chrono>
#include <cstddef>
#include <vector>

#include "message/message.hpp"

namespace mq {

class MessageBatch {
  public:
    explicit MessageBatch(std::size_t max_bytes = 16 * 1024, int32_t linger_ms = 5);

    bool Add(const Message& msg);
    bool IsReady() const;
    std::vector<Message> Drain();
    std::size_t Bytes() const { return bytes_; }

  private:
    std::vector<Message> messages_;
    std::size_t bytes_ = 0;
    std::size_t max_bytes_;
    std::chrono::steady_clock::time_point first_append_;
    std::chrono::milliseconds linger_;
};

}  // namespace mq
