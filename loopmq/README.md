# Distributed Message Queue (C++17)

A high-performance, distributed message queue built from scratch in modern C++ (C++17). This project implements a lightweight version of Kafka's core mechanics, including a disk-based Write-Ahead Log (WAL), custom binary wire protocol, TCP networking, and consumer offset tracking.

## Features

- **Disk-based Storage Engine:** Append-only Write-Ahead Log (WAL) with O(1) read seeks using in-memory indices.
- **Segment Rolling & Retention:** Automatically rolls active segments based on size and cleans up expired segments based on time retention policies.
- **Custom Wire Protocol:** Binary protocol with length-prefixed framing and CRC32 data integrity validation.
- **TCP Networking:** Custom TCP server/client implementation using Winsock2 (Windows) / POSIX sockets (Linux) with thread-per-connection architecture.
- **Message Batching:** Producer supports size-based and linger-based message batching for high throughput.
- **Consumer State Management:** Persists consumer group offsets to disk to ensure message tracking.
- **Zero Dependencies:** Built entirely with C++17 standard library and native OS socket APIs.

## Architecture

The system consists of three main components:
1. **Broker:** TCP server that manages topics, partitions, and the underlying disk storage (WAL). Dispatches requests for Produce, Fetch, Metadata, and CommitOffset.
2. **Producer:** TCP client that routes messages to partitions (via key hashing) and batches them before sending to the broker.
3. **Consumer:** TCP client that polls for messages from subscribed topics and commits offsets synchronously.

## Build Instructions

### Prerequisites
- CMake 3.20+
- A C++17 compatible compiler (GCC, Clang, MSVC, MinGW)
- Ninja (optional, but recommended)

### Build Steps

```bash
git clone https://github.com/Thaibaogoanh/MesageQueue.git
cd MesageQueue
cmake -B build -G Ninja
cmake --build build
```

## Running the Demo

The project includes an End-to-End (E2E) demo that runs the complete pipeline: Producer → TCP → Broker → WAL → TCP → Consumer.

Run the all-in-one demo:
```bash
.\build\mq_demo.exe all
```

Or run the components separately in different terminals:
```bash
# Terminal 1: Start the broker
.\build\mq_demo.exe broker

# Terminal 2: Start the consumer
.\build\mq_demo.exe consumer

# Terminal 3: Run the producer
.\build\mq_demo.exe producer
```

## Standalone Broker

`loopmq-broker` runs the broker as a server process (used by the Ledgerline `ledger/` module and its tests):

```bash
cmake --build build --target loopmq-broker
./build/loopmq-broker --data ./mq-data --port 9092 --fsync every
```

It prints `loopmq-broker listening on HOST:PORT` once bound and runs until SIGINT/SIGTERM. Every acknowledged Produce is fsynced and every acknowledged CommitOffset is fsynced and atomically renamed, so `kill -9` loses nothing that was acknowledged. Consumers read their group's position back with the `OffsetFetch` request (api key 9). Protocol reference and design notes: [../docs/loopmq/01-integration-changes.md](../docs/loopmq/01-integration-changes.md).

Since phase 4 the broker is one event-loop thread (epoll on Linux, WSAPoll on Windows) plus one storage thread doing **group commit**: one fsync acknowledges every Produce that arrived meanwhile. Consumers only see records below the durable watermark, and Fetch v2 long-polls (`max_wait_ms`). `--group-commit off` keeps the old fsync-per-request behaviour for comparison. Design, measurements and the Redpanda comparison: [../docs/loopmq/02-event-loop-group-commit.md](../docs/loopmq/02-event-loop-group-commit.md).

```bash
./build/loopmq-bench produce --port 9092 --conns 16 --requests 250   # durable records/s, ACK latency
./build/loopmq-bench e2e --port 9092 --poll long                     # publish -> consumer latency
```

## Running Tests

The project includes a comprehensive suite of 12 unit tests (testing serialization, batching, WAL segments, etc.) with no external dependencies.

```bash
.\build\mq_tests.exe
```
