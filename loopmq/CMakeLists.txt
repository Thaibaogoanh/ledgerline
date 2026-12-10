cmake_minimum_required(VERSION 3.20)
project(MessageQueueCplusplus VERSION 0.2.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_library(mqcore
    src/common/crc.cpp
    src/message/message.cpp
    src/message/batch.cpp
    src/message/serialization.cpp
    src/storage/disk.cpp
    src/storage/segment.cpp
    src/storage/partition.cpp
    src/storage/state_store.cpp
    src/network/protocol.cpp
    src/network/tcp.cpp
    src/network/tcp_server.cpp
    src/network/poller.cpp
    src/broker/broker.cpp
    src/producer/producer.cpp
    src/consumer/consumer.cpp
)

target_include_directories(mqcore PUBLIC include)

find_package(Threads REQUIRED)
target_link_libraries(mqcore PUBLIC Threads::Threads)

# Link Winsock2 on Windows
if(WIN32)
    target_link_libraries(mqcore PUBLIC ws2_32)
endif()

# ---- Main demo executable ----
add_executable(mq_demo src/main.cpp)
target_link_libraries(mq_demo PRIVATE mqcore)

# ---- Standalone broker server ----
add_executable(loopmq-broker src/broker_main.cpp)
target_link_libraries(loopmq-broker PRIVATE mqcore)

# ---- Load generator (benchmarks) ----
add_executable(loopmq-bench src/bench_main.cpp)
target_link_libraries(loopmq-bench PRIVATE mqcore)

# ---- Unit Tests ----
add_executable(mq_tests tests/test_main.cpp tests/power_loss_tests.cpp)
target_link_libraries(mq_tests PRIVATE mqcore)
