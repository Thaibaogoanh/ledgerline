package dev.ledgerline.bus;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.ledgerline.bus.loopmq.LoopMqClient;
import dev.ledgerline.bus.loopmq.LoopMqEventBus;
import dev.ledgerline.testsupport.ServerProcess;
import java.io.DataOutputStream;
import java.io.InputStream;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** The contract against the real loopmq-broker process, plus crash tests. */
class LoopMqEventBusTest extends EventBusContract {

    @TempDir
    static Path dir;

    static ServerProcess broker;

    @BeforeAll
    static void start() {
        broker = ServerProcess.loopmq(dir);
    }

    @AfterAll
    static void stop() {
        if (broker != null) {
            broker.close();
        }
    }

    @Override
    protected EventBus connect() {
        return new LoopMqEventBus("127.0.0.1", broker.port());
    }

    @Test
    void kill_9_broker_keeps_acknowledged_records_and_committed_offsets() {
        String topic = freshTopic();
        try (EventBus bus = connect()) {
            for (int i = 0; i < 20; i++) {
                bus.publish(topic, "k", ("v" + i).getBytes(StandardCharsets.UTF_8));
            }
            try (BusConsumer c = bus.subscribe("g", topic)) {
                drain(c, 20);
                c.commit(15);
            }
        }
        // Every publish above returned => fsynced. Every commit returned OK =>
        // fsynced + renamed. So a hard kill must lose nothing.
        broker.restart();
        try (EventBus bus = connect(); BusConsumer c = bus.subscribe("g", topic)) {
            assertEquals(15, c.committed());
            List<BusRecord> rest = drain(c, 5);
            assertEquals(List.of(15L, 16L, 17L, 18L, 19L), rest.stream().map(BusRecord::offset).toList());
            assertEquals(20, bus.publish(topic, "k", "after".getBytes(StandardCharsets.UTF_8)));
        }
    }

    @Test
    void long_poll_hands_over_a_record_within_milliseconds_of_its_ack() throws Exception {
        String topic = freshTopic();
        try (EventBus bus = connect(); BusConsumer c = bus.subscribe("lp", topic)) {
            CompletableFuture<Long> received = CompletableFuture.supplyAsync(() -> {
                List<BusRecord> got = c.poll(Duration.ofSeconds(8), 10);
                assertEquals(1, got.size());
                return System.nanoTime();
            });
            Thread.sleep(300);  // the consumer is parked on the broker by now
            bus.publish(topic, "k", "v".getBytes(StandardCharsets.UTF_8));
            long acked = System.nanoTime();
            long lagMs = TimeUnit.NANOSECONDS.toMillis(received.get(5, TimeUnit.SECONDS) - acked);
            // The broker answers the parked Fetch in the same loop iteration
            // that sends the producer its ACK; the phase-3 sleep loop could
            // add up to 50 ms here.
            assertTrue(lagMs < 40, "delivery lag after ACK: " + lagMs + " ms");
        }
    }

    @Test
    void closing_a_consumer_interrupts_its_parked_long_poll() throws Exception {
        try (EventBus bus = connect()) {
            BusConsumer c = bus.subscribe("lp2", freshTopic());
            CompletableFuture<List<BusRecord>> poll =
                    CompletableFuture.supplyAsync(() -> c.poll(Duration.ofSeconds(9), 10));
            Thread.sleep(200);
            long t0 = System.nanoTime();
            c.close();  // must not wait for the 9 s poll to give up the monitor
            assertTrue(TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0) < 1_000);
            // the parked poll ends now (with an error: its socket is gone)
            try {
                poll.get(3, TimeUnit.SECONDS);
            } catch (java.util.concurrent.ExecutionException expected) {
                assertTrue(expected.getCause() instanceof BusException, expected.toString());
            }
        }
    }

    @Test
    void client_fails_fast_when_the_broker_dies_mid_session() {
        LoopMqClient client = new LoopMqClient("127.0.0.1", broker.port());
        client.fetchCommittedOffset("g", freshTopic(), 0);
        broker.restart();  // the old connection is gone
        assertThrows(BusException.class, () -> client.fetchCommittedOffset("g", "t", 0));
        client.close();
    }

    @Test
    void broker_answers_unknown_api_key_with_an_error_instead_of_hanging() throws Exception {
        try (Socket s = new Socket("127.0.0.1", broker.port())) {
            s.setSoTimeout(5_000);
            DataOutputStream out = new DataOutputStream(s.getOutputStream());
            // [len=8][api=42][ver=1][corr=77], all little-endian
            out.write(new byte[] {8, 0, 0, 0, 42, 0, 1, 0, 77, 0, 0, 0});
            out.flush();
            InputStream in = s.getInputStream();
            byte[] resp = in.readNBytes(4 + 6);
            assertEquals(10, resp.length);
            assertEquals(77, resp[4]);  // correlation id echoed
            assertEquals(5, resp[8]);   // ErrorCode::InvalidRequest
        }
    }
}
