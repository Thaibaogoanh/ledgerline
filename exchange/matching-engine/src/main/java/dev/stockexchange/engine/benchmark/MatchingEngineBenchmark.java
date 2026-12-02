package dev.stockexchange.engine.benchmark;

import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.Side;
import dev.stockexchange.engine.DeterministicMatchingEngine;
import org.openjdk.jmh.annotations.Benchmark;
import org.openjdk.jmh.annotations.BenchmarkMode;
import org.openjdk.jmh.annotations.Fork;
import org.openjdk.jmh.annotations.Level;
import org.openjdk.jmh.annotations.Measurement;
import org.openjdk.jmh.annotations.Mode;
import org.openjdk.jmh.annotations.OutputTimeUnit;
import org.openjdk.jmh.annotations.Scope;
import org.openjdk.jmh.annotations.Setup;
import org.openjdk.jmh.annotations.State;
import org.openjdk.jmh.annotations.Warmup;

import java.util.concurrent.TimeUnit;

@BenchmarkMode(Mode.SampleTime)
@OutputTimeUnit(TimeUnit.MICROSECONDS)
@Warmup(iterations = 5, time = 2)
@Measurement(iterations = 8, time = 3)
@Fork(value = 3, jvmArgsAppend = {
        "-Xms2g",
        "-Xmx2g",
        "-XX:+AlwaysPreTouch"
})
public class MatchingEngineBenchmark {
    @Benchmark
    public Object crossingOrder(EngineState state) {
        long id = state.nextId++;
        state.engine.submit(new NewOrderCommand(
                id,
                "sell-" + id,
                2,
                "AAPL",
                Side.SELL,
                10_000,
                1,
                id
        ));
        return state.engine.submit(new NewOrderCommand(
                id + 1_000_000_000L,
                "buy-" + id,
                1,
                "AAPL",
                Side.BUY,
                10_000,
                1,
                id
        ));
    }

    @State(Scope.Thread)
    public static class EngineState {
        DeterministicMatchingEngine engine;
        long nextId;

        @Setup(Level.Iteration)
        public void setup() {
            engine = new DeterministicMatchingEngine();
            nextId = 1;
        }
    }
}
