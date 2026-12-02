package dev.stockexchange.benchmark.webflux;

import dev.stockexchange.benchmark.BenchmarkHandler;
import dev.stockexchange.benchmark.BenchmarkOrder;
import dev.stockexchange.contracts.OrderResult;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RestController;
import reactor.core.publisher.Mono;
import reactor.core.scheduler.Schedulers;

@RestController
@RequestMapping("/benchmark/orders")
public class BenchmarkController {
    private final BenchmarkHandler handler;

    public BenchmarkController(BenchmarkHandler handler) {
        this.handler = handler;
    }

    @PostMapping
    Mono<OrderResult> place(@RequestBody BenchmarkOrder order) {
        return Mono.fromCallable(() -> handler.handle(order))
                .subscribeOn(Schedulers.boundedElastic());
    }
}
