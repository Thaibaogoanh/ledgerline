package dev.ledgerline.ledger;

import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Map;

/**
 * JSON encoding of {@link Execution}, compatible with what Jackson produces
 * for the exchange's record (flat object, integer numbers, one string).
 * A 60-line strict parser instead of a JSON library: the shape is fixed, and
 * anything else (floats, nesting, missing fields) must be REJECTED, not
 * guessed, because a guessed price is a wrong balance.
 */
public final class ExecutionCodec {
    private ExecutionCodec() {}

    public static byte[] encode(Execution e) {
        String json = "{\"executionId\":" + e.executionId()
                + ",\"sequence\":" + e.sequence()
                + ",\"buyOrderId\":" + e.buyOrderId()
                + ",\"sellOrderId\":" + e.sellOrderId()
                + ",\"buyAccountId\":" + e.buyAccountId()
                + ",\"sellAccountId\":" + e.sellAccountId()
                + ",\"symbol\":\"" + escape(e.symbol()) + "\""
                + ",\"price\":" + e.price()
                + ",\"quantity\":" + e.quantity() + "}";
        return json.getBytes(StandardCharsets.UTF_8);
    }

    /** @throws IllegalArgumentException if the bytes are not a valid execution */
    public static Execution decode(byte[] bytes) {
        Map<String, Object> f = new Parser(new String(bytes, StandardCharsets.UTF_8)).object();
        return new Execution(
                num(f, "executionId"), num(f, "sequence"), num(f, "buyOrderId"), num(f, "sellOrderId"),
                num(f, "buyAccountId"), num(f, "sellAccountId"), str(f, "symbol"),
                num(f, "price"), num(f, "quantity"));
    }

    private static long num(Map<String, Object> f, String k) {
        if (!(f.get(k) instanceof Long v)) {
            throw new IllegalArgumentException("field " + k + " must be an integer");
        }
        return v;
    }

    private static String str(Map<String, Object> f, String k) {
        if (!(f.get(k) instanceof String v)) {
            throw new IllegalArgumentException("field " + k + " must be a string");
        }
        return v;
    }

    private static String escape(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }

    private static final class Parser {
        private final String s;
        private int i;

        Parser(String s) {
            this.s = s;
        }

        Map<String, Object> object() {
            Map<String, Object> out = new HashMap<>();
            ws();
            expect('{');
            ws();
            if (peek() == '}') {
                i++;
                return end(out);
            }
            while (true) {
                ws();
                String key = string();
                ws();
                expect(':');
                ws();
                Object v = peek() == '"' ? string() : integer();
                if (out.put(key, v) != null) {
                    throw new IllegalArgumentException("duplicate field " + key);
                }
                ws();
                char c = next();
                if (c == '}') {
                    return end(out);
                }
                if (c != ',') {
                    throw new IllegalArgumentException("expected , or } at " + (i - 1));
                }
            }
        }

        private Map<String, Object> end(Map<String, Object> out) {
            ws();
            if (i != s.length()) {
                throw new IllegalArgumentException("trailing data at " + i);
            }
            return out;
        }

        private String string() {
            expect('"');
            StringBuilder b = new StringBuilder();
            while (true) {
                char c = next();
                if (c == '"') {
                    return b.toString();
                }
                if (c == '\\') {
                    char e = next();
                    if (e != '"' && e != '\\' && e != '/') {
                        throw new IllegalArgumentException("unsupported escape \\" + e);
                    }
                    c = e;
                }
                b.append(c);
            }
        }

        private Long integer() {
            int start = i;
            if (peek() == '-') {
                i++;
            }
            while (i < s.length() && Character.isDigit(s.charAt(i))) {
                i++;
            }
            if (i < s.length() && (s.charAt(i) == '.' || s.charAt(i) == 'e' || s.charAt(i) == 'E')) {
                throw new IllegalArgumentException("non-integer number at " + start);
            }
            try {
                return Long.parseLong(s.substring(start, i));
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("bad number at " + start, e);
            }
        }

        private void ws() {
            while (i < s.length() && Character.isWhitespace(s.charAt(i))) {
                i++;
            }
        }

        private char peek() {
            if (i >= s.length()) {
                throw new IllegalArgumentException("unexpected end of input");
            }
            return s.charAt(i);
        }

        private char next() {
            char c = peek();
            i++;
            return c;
        }

        private void expect(char c) {
            if (next() != c) {
                throw new IllegalArgumentException("expected '" + c + "' at " + (i - 1));
            }
        }
    }
}
