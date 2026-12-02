package dev.stockexchange.benchmark.webflux;

import dev.stockexchange.benchmark.BenchmarkHandler;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.context.annotation.Bean;

@SpringBootApplication
public class WebFluxBenchmarkApplication {
    public static void main(String[] args) {
        SpringApplication.run(WebFluxBenchmarkApplication.class, args);
    }

    @Bean(destroyMethod = "close")
    BenchmarkHandler benchmarkHandler() {
        return new BenchmarkHandler();
    }
}
