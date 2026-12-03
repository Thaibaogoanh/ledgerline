package dev.ledgerline.bus.kafka;

import dev.ledgerline.bus.BusConsumer;
import dev.ledgerline.bus.BusException;
import dev.ledgerline.bus.BusRecord;
import dev.ledgerline.bus.EventBus;
import java.time.Duration;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import org.apache.kafka.clients.admin.Admin;
import org.apache.kafka.clients.admin.AdminClientConfig;
import org.apache.kafka.clients.admin.NewTopic;
import org.apache.kafka.clients.consumer.ConsumerConfig;
import org.apache.kafka.clients.consumer.ConsumerRecord;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.clients.consumer.OffsetAndMetadata;
import org.apache.kafka.clients.producer.KafkaProducer;
import org.apache.kafka.clients.producer.ProducerConfig;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.apache.kafka.common.TopicPartition;
import org.apache.kafka.common.errors.TopicExistsException;
import org.apache.kafka.common.serialization.ByteArrayDeserializer;
import org.apache.kafka.common.serialization.ByteArraySerializer;
import org.apache.kafka.common.serialization.StringDeserializer;
import org.apache.kafka.common.serialization.StringSerializer;

/**
 * {@link EventBus} over Kafka or Redpanda (same wire protocol).
 *
 * <p>To give exactly the port's semantics, the consumer does NOT join a
 * consumer group with subscribe()/rebalancing. It uses {@code assign()} on
 * partition 0 and still sets group.id, which Kafka allows: the group's
 * committed offset is read with committed() and written with commitSync().
 * Rebalancing (several instances sharing partitions) is a later step.
 */
public final class KafkaEventBus implements EventBus {

    private static final int PARTITION = 0;

    private final String bootstrap;
    private final KafkaProducer<String, byte[]> producer;
    private final Admin admin;
    private final Set<String> knownTopics = ConcurrentHashMap.newKeySet();

    public KafkaEventBus(String bootstrap) {
        this.bootstrap = bootstrap;
        Properties p = new Properties();
        p.put(ProducerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrap);
        // acks=all + idempotence: the ack means "in the in-sync replicas", and a
        // retried send after a lost ack is deduplicated by the broker
        // (producer id + sequence number), so retries never duplicate.
        p.put(ProducerConfig.ACKS_CONFIG, "all");
        p.put(ProducerConfig.ENABLE_IDEMPOTENCE_CONFIG, "true");
        p.put(ProducerConfig.LINGER_MS_CONFIG, "0");
        p.put(ProducerConfig.KEY_SERIALIZER_CLASS_CONFIG, StringSerializer.class.getName());
        p.put(ProducerConfig.VALUE_SERIALIZER_CLASS_CONFIG, ByteArraySerializer.class.getName());
        this.producer = new KafkaProducer<>(p);
        Properties a = new Properties();
        a.put(AdminClientConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrap);
        this.admin = Admin.create(a);
    }

    /** Creates the topic with one partition if it does not exist yet. */
    private void ensureTopic(String topic) {
        if (knownTopics.contains(topic)) {
            return;
        }
        try {
            admin.createTopics(List.of(new NewTopic(topic, 1, (short) 1))).all().get(30, TimeUnit.SECONDS);
        } catch (ExecutionException e) {
            if (!(e.getCause() instanceof TopicExistsException)) {
                throw new BusException("cannot create topic " + topic, e.getCause());
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new BusException("interrupted creating topic " + topic, e);
        } catch (TimeoutException e) {
            throw new BusException("timed out creating topic " + topic, e);
        }
        knownTopics.add(topic);
    }

    @Override
    public long publish(String topic, String key, byte[] value) {
        ensureTopic(topic);
        try {
            return producer.send(new ProducerRecord<>(topic, PARTITION, key, value))
                    .get(30, TimeUnit.SECONDS)
                    .offset();
        } catch (ExecutionException e) {
            throw new BusException("publish to " + topic + " failed", e.getCause());
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new BusException("interrupted publishing to " + topic, e);
        } catch (TimeoutException e) {
            throw new BusException("publish to " + topic + " timed out", e);
        }
    }

    @Override
    public BusConsumer subscribe(String group, String topic) {
        ensureTopic(topic);
        return new Consumer(group, topic);
    }

    @Override
    public String name() {
        return "kafka";
    }

    @Override
    public void close() {
        producer.close(Duration.ofSeconds(5));
        admin.close(Duration.ofSeconds(5));
    }

    private final class Consumer implements BusConsumer {
        private final KafkaConsumer<String, byte[]> consumer;
        private final TopicPartition tp;
        private final Deque<BusRecord> buffered = new ArrayDeque<>();
        private long position;

        Consumer(String group, String topic) {
            Properties p = new Properties();
            p.put(ConsumerConfig.BOOTSTRAP_SERVERS_CONFIG, bootstrap);
            p.put(ConsumerConfig.GROUP_ID_CONFIG, group);
            p.put(ConsumerConfig.ENABLE_AUTO_COMMIT_CONFIG, "false");  // we commit after the DB commit
            p.put(ConsumerConfig.AUTO_OFFSET_RESET_CONFIG, "earliest");
            p.put(ConsumerConfig.ISOLATION_LEVEL_CONFIG, "read_committed");
            p.put(ConsumerConfig.KEY_DESERIALIZER_CLASS_CONFIG, StringDeserializer.class.getName());
            p.put(ConsumerConfig.VALUE_DESERIALIZER_CLASS_CONFIG, ByteArrayDeserializer.class.getName());
            this.consumer = new KafkaConsumer<>(p);
            this.tp = new TopicPartition(topic, PARTITION);
            consumer.assign(List.of(tp));
            long c = committed();
            if (c >= 0) {
                consumer.seek(tp, c);
            } else {
                consumer.seekToBeginning(List.of(tp));
            }
            this.position = consumer.position(tp);
        }

        @Override
        public List<BusRecord> poll(Duration timeout, int maxRecords) {
            if (buffered.isEmpty()) {
                for (ConsumerRecord<String, byte[]> r : consumer.poll(timeout)) {
                    buffered.add(new BusRecord(r.topic(), r.partition(), r.offset(), r.key(), r.value()));
                }
            }
            List<BusRecord> out = new ArrayList<>(Math.min(maxRecords, buffered.size()));
            while (out.size() < maxRecords && !buffered.isEmpty()) {
                out.add(buffered.poll());
            }
            if (!out.isEmpty()) {
                position = out.get(out.size() - 1).offset() + 1;
            }
            return out;
        }

        @Override
        public long position() {
            return position;
        }

        @Override
        public void commit(long nextOffset) {
            consumer.commitSync(Map.of(tp, new OffsetAndMetadata(nextOffset)));
        }

        @Override
        public long committed() {
            OffsetAndMetadata m = consumer.committed(Set.of(tp)).get(tp);
            return m == null ? -1 : m.offset();
        }

        @Override
        public void close() {
            consumer.close(Duration.ofSeconds(5));
        }
    }
}
