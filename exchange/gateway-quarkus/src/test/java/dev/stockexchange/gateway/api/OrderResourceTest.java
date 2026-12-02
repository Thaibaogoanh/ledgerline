package dev.stockexchange.gateway.api;

import io.quarkus.test.junit.QuarkusTest;
import io.restassured.http.ContentType;
import org.junit.jupiter.api.Test;

import static io.restassured.RestAssured.given;
import static org.hamcrest.Matchers.equalTo;
import static org.hamcrest.Matchers.hasSize;

@QuarkusTest
class OrderResourceTest {
    @Test
    void acceptsAndMatchesOrders() {
        given()
                .contentType(ContentType.JSON)
                .body("""
                        {
                          "clientOrderId":"sell-api",
                          "accountId":2,
                          "symbol":"AAPL",
                          "side":"SELL",
                          "price":10000,
                          "quantity":5
                        }
                        """)
                .when()
                .post("/api/v1/orders")
                .then()
                .statusCode(202)
                .body("status", equalTo("ACCEPTED"));

        given()
                .contentType(ContentType.JSON)
                .body("""
                        {
                          "clientOrderId":"buy-api",
                          "accountId":1,
                          "symbol":"AAPL",
                          "side":"BUY",
                          "price":10000,
                          "quantity":3
                        }
                        """)
                .when()
                .post("/api/v1/orders")
                .then()
                .statusCode(202)
                .body("status", equalTo("FILLED"))
                .body("executions", hasSize(1))
                .body("executions[0].price", equalTo(10000))
                .body("executions[0].quantity", equalTo(3));
    }

    @Test
    void rejectsInvalidQuantityBeforeEngine() {
        given()
                .contentType(ContentType.JSON)
                .body("""
                        {
                          "clientOrderId":"bad",
                          "accountId":1,
                          "symbol":"AAPL",
                          "side":"BUY",
                          "price":10000,
                          "quantity":0
                        }
                        """)
                .when()
                .post("/api/v1/orders")
                .then()
                .statusCode(400);
    }
}
