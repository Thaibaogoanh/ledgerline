#include "message/batch.hpp"

namespace mq {

MessageBatch::MessageBatch(std::size_t max_bytes, int32_t linger_ms)
    : max_bytes_(max_bytes), linger_(linger_ms) {}

bool MessageBatch::Add(const Message& msg) {
    const std::size_t msg_bytes = msg.value.size() + msg.key.size();
    if (!messages_.empty() && bytes_ + msg_bytes > max_bytes_) {
        return false;
    }
    if (messages_.empty()) {
        first_append_ = std::chrono::steady_clock::now();
    }
    messages_.push_back(msg);
    bytes_ += msg_bytes;
    return true;
}

bool MessageBatch::IsReady() const {
    if (messages_.empty()) {
        return false;
    }
    if (bytes_ >= max_bytes_) {
        return true;
    }
    return std::chrono::steady_clock::now() - first_append_ >= linger_;
}

std::vector<Message> MessageBatch::Drain() {
    bytes_ = 0;
    auto out = std::move(messages_);
    messages_.clear();
    return out;
}

}  // namespace mq
