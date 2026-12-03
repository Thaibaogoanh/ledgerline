package dev.ledgerline.settlement;

import dev.ledgerline.bus.EventBus;
import dev.ledgerline.bus.loopmq.LoopMqEventBus;
import dev.ledgerline.testsupport.ServerProcess;
import java.nio.file.Path;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.io.TempDir;

/** Pipeline on our own stack: loopmq-broker -> worker -> loopdb-server. */
class LoopMqPipelineTest extends SettlementPipelineContract {

    @TempDir
    static Path mqDir;

    static ServerProcess broker;

    @BeforeAll
    static void startBroker() {
        broker = ServerProcess.loopmq(mqDir);
    }

    @AfterAll
    static void stopBroker() {
        if (broker != null) {
            broker.close();
        }
    }

    @Override
    protected EventBus connect() {
        return new LoopMqEventBus("127.0.0.1", broker.port());
    }
}
