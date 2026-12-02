#include <chrono>
#include <iostream>
#include <string>
#include <thread>

#include "broker/broker.hpp"
#include "common/config.hpp"
#include "common/logger.hpp"
#include "consumer/consumer.hpp"
#include "producer/producer.hpp"

int main(int argc, char* argv[]) {
    mq::Logger::Instance().SetLevel(mq::LogLevel::Info);

    std::string mode = (argc > 1) ? argv[1] : "all";

    // ============================================================
    //  Mode: broker — Run broker only (for multi-process demo)
    // ============================================================
    if (mode == "broker") {
        mq::BrokerConfig cfg;
        cfg.data_dir = "mq_data";
        cfg.segment_max_bytes = 1024 * 1024;  // 1MB
        cfg.port = 9092;

        mq::Broker broker(cfg);
        broker.CreateTopic("orders", 1);
        broker.Start();

        std::cout << "Broker running on port 9092. Press Enter to stop.\n";
        std::cin.get();
        broker.Stop();
        return 0;
    }

    // ============================================================
    //  Mode: producer — Run producer only
    // ============================================================
    if (mode == "producer") {
        mq::ProducerConfig pcfg;
        pcfg.bootstrap_servers = {"127.0.0.1:9092"};
        pcfg.batch_size = 4096;
        pcfg.linger_ms = 10;

        mq::Producer producer(pcfg);
        if (!producer.Connect()) {
            std::cerr << "Failed to connect producer!\n";
            return 1;
        }

        std::cout << "\n=== Producer: sending 20 messages ===\n";
        for (int i = 0; i < 20; ++i) {
            mq::Message msg;
            msg.topic = "orders";
            msg.partition = 0;
            std::string key_str = "user-" + std::to_string(i % 5);
            std::string val_str = "order-" + std::to_string(i);
            msg.key.assign(key_str.begin(), key_str.end());
            msg.value.assign(val_str.begin(), val_str.end());
            msg.tags = {"checkout"};

            auto future = producer.Send(msg);
            auto md = future.get();
            std::cout << "  Sent: " << val_str
                      << " → offset=" << md.offset << "\n";
        }
        producer.Flush();
        producer.Close();
        std::cout << "Producer done.\n";
        return 0;
    }

    // ============================================================
    //  Mode: consumer — Run consumer only
    // ============================================================
    if (mode == "consumer") {
        mq::ConsumerConfig ccfg;
        ccfg.bootstrap_servers = {"127.0.0.1:9092"};
        ccfg.group_id = "order-processor";

        mq::Consumer consumer(ccfg);
        if (!consumer.Connect()) {
            std::cerr << "Failed to connect consumer!\n";
            return 1;
        }
        consumer.Subscribe({"orders"});

        std::cout << "\n=== Consumer [order-processor]: polling ===\n";
        int empty_polls = 0;
        while (empty_polls < 3) {
            auto messages = consumer.Poll(1000);
            if (messages.empty()) {
                ++empty_polls;
                std::cout << "  (no messages, poll " << empty_polls << "/3)\n";
                continue;
            }
            empty_polls = 0;
            for (const auto& m : messages) {
                std::string val(m.value.begin(), m.value.end());
                std::cout << "  Received: offset=" << m.offset
                          << " topic=" << m.topic
                          << " value=" << val << "\n";
            }
        }
        consumer.CommitSync();
        consumer.Close();
        std::cout << "Consumer done.\n";
        return 0;
    }

    // ============================================================
    //  Mode: all — Run everything in one process (integration demo)
    // ============================================================
    std::cout << "\n"
              << "╔══════════════════════════════════════════════════╗\n"
              << "║   Distributed Message Queue — E2E Demo          ║\n"
              << "║   Producer → TCP → Broker → TCP → Consumer      ║\n"
              << "╚══════════════════════════════════════════════════╝\n\n";

    // 1. Start Broker
    mq::BrokerConfig bcfg;
    bcfg.data_dir = "mq_data";
    bcfg.segment_max_bytes = 4096;
    bcfg.port = 9092;

    mq::Broker broker(bcfg);
    broker.CreateTopic("orders", 1);
    broker.Start();

    std::this_thread::sleep_for(std::chrono::milliseconds(200));

    // 2. Producer sends messages
    mq::ProducerConfig pcfg;
    pcfg.bootstrap_servers = {"127.0.0.1:9092"};
    pcfg.batch_size = 16384;
    pcfg.linger_ms = 5;

    mq::Producer producer(pcfg);
    if (!producer.Connect()) {
        std::cerr << "Producer connect failed!\n";
        broker.Stop();
        return 1;
    }

    std::cout << "=== PHASE 1: Producer sending 15 messages via TCP ===\n\n";
    for (int i = 0; i < 15; ++i) {
        mq::Message msg;
        msg.topic = "orders";
        msg.partition = 0;
        std::string val = "order-" + std::to_string(i);
        msg.key = {'u', 's', 'e', 'r'};
        msg.value.assign(val.begin(), val.end());

        auto future = producer.Send(msg);
        auto md = future.get();
        std::cout << "  [PRODUCER] Sent: " << val
                  << " → offset=" << md.offset << "\n";
    }
    producer.Flush();
    producer.Close();

    std::cout << "\n=== PHASE 2: Consumer polling messages via TCP ===\n\n";

    // 3. Consumer reads messages
    mq::ConsumerConfig ccfg;
    ccfg.bootstrap_servers = {"127.0.0.1:9092"};
    ccfg.group_id = "order-processor";

    mq::Consumer consumer(ccfg);
    if (!consumer.Connect()) {
        std::cerr << "Consumer connect failed!\n";
        broker.Stop();
        return 1;
    }
    consumer.Subscribe({"orders"});

    auto messages = consumer.Poll(2000);
    for (const auto& m : messages) {
        std::string val(m.value.begin(), m.value.end());
        std::cout << "  [CONSUMER] Received: offset=" << m.offset
                  << " topic=" << m.topic
                  << " value=" << val << "\n";
    }

    std::cout << "\n=== PHASE 3: Committing offsets ===\n\n";
    consumer.CommitSync();
    std::cout << "  [CONSUMER] Offsets committed for group '"
              << ccfg.group_id << "'\n";

    consumer.Close();

    std::cout << "\n=== SUMMARY ===\n"
              << "  Messages produced: 15\n"
              << "  Messages consumed: " << messages.size() << "\n"
              << "  Segments created:  (check mq_data/orders-0/)\n\n";

    broker.Stop();

    std::cout << "Demo complete!\n";
    return 0;
}
