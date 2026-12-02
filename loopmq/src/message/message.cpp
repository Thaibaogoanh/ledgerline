#include "message/message.hpp"

namespace mq {

bool ValidateMessage(const Message& msg) {
    return !msg.topic.empty() && !msg.value.empty();
}

}  // namespace mq
