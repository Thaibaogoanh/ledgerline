package dev.stockexchange.engine.stress;

import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.Side;
import dev.stockexchange.engine.DisruptorTradingService;
import org.openjdk.jcstress.annotations.Actor;
import org.openjdk.jcstress.annotations.Expect;
import org.openjdk.jcstress.annotations.JCStressTest;
import org.openjdk.jcstress.annotations.Outcome;
import org.openjdk.jcstress.annotations.State;
import org.openjdk.jcstress.infra.results.JJ_Result;

@JCStressTest
@Outcome(id = "1, 2", expect = Expect.ACCEPTABLE)
@Outcome(id = "2, 1", expect = Expect.ACCEPTABLE)
@State
public class DisruptorSubmissionStress {
    private final DisruptorTradingService service =
            new DisruptorTradingService();

    @Actor
    public void submitFirst(JJ_Result result) {
        result.r1 = service.submit(order(1, "one")).orderId();
    }

    @Actor
    public void submitSecond(JJ_Result result) {
        result.r2 = service.submit(order(2, "two")).orderId();
    }

    private static NewOrderCommand order(long id, String clientOrderId) {
        return new NewOrderCommand(
                id,
                clientOrderId,
                id,
                "STRESS",
                Side.BUY,
                1,
                1,
                id
        );
    }
}
