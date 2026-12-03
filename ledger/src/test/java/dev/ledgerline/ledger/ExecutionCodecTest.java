package dev.ledgerline.ledger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.nio.charset.StandardCharsets;
import java.util.List;
import org.junit.jupiter.api.Test;

class ExecutionCodecTest {

    @Test
    void round_trips_and_reads_what_jackson_writes() {
        Execution e = new Execution(9, 1, 2, 3, 4, 5, "AC\"ME", 10_050, 7);
        assertEquals(e, ExecutionCodec.decode(ExecutionCodec.encode(e)));

        // Field order and whitespace as a Jackson-serialised record might have them.
        String jackson = " { \"symbol\" : \"ACME\", \"price\":10050,\"quantity\":7,\"executionId\":9,"
                + "\"sequence\":1,\"buyOrderId\":2,\"sellOrderId\":3,\"buyAccountId\":4,\"sellAccountId\":5 } ";
        assertEquals(new Execution(9, 1, 2, 3, 4, 5, "ACME", 10_050, 7),
                ExecutionCodec.decode(jackson.getBytes(StandardCharsets.UTF_8)));
    }

    @Test
    void rejects_anything_it_would_have_to_guess() {
        String ok = "\"executionId\":9,\"sequence\":1,\"buyOrderId\":2,\"sellOrderId\":3,"
                + "\"buyAccountId\":4,\"sellAccountId\":5,\"symbol\":\"ACME\",\"quantity\":7";
        for (String bad : List.of(
                "{" + ok + ",\"price\":100.5}",          // money as a float
                "{" + ok + ",\"price\":1e3}",
                "{" + ok + "}",                          // missing price
                "{" + ok + ",\"price\":\"100\"}",        // number as string
                "{" + ok + ",\"price\":0}",              // not positive
                "{" + ok + ",\"price\":5,\"price\":6}",  // duplicate key
                "{" + ok + ",\"price\":99999999999999999999}",  // > Long.MAX
                "{" + ok + ",\"price\":5} trailing",
                "",
                "{not json")) {
            assertThrows(IllegalArgumentException.class,
                    () -> ExecutionCodec.decode(bad.getBytes(StandardCharsets.UTF_8)), bad);
        }
    }

    @Test
    void trade_legs_sum_to_zero_per_asset_and_are_sorted() {
        Execution e = new Execution(1, 1, 1, 1, 20, 10, "ACME", 12_345, 17);
        List<Posting> legs = Posting.forTrade(e, 10);
        assertEquals(0, legs.stream().filter(p -> p.asset().equals("USD")).mapToLong(Posting::amount).sum());
        assertEquals(0, legs.stream().filter(p -> p.asset().equals("ACME")).mapToLong(Posting::amount).sum());
        for (int i = 1; i < legs.size(); i++) {
            Posting a = legs.get(i - 1);
            Posting b = legs.get(i);
            int c = a.account().compareTo(b.account());
            assertEquals(true, c < 0 || (c == 0 && a.asset().compareTo(b.asset()) < 0));
        }
        // Fee rounds down: 12_345 * 17 = 209_865 -> 209.865 cents per side -> 209.
        assertEquals(209, Posting.fee(209_865, 10));
    }
}
