#!/usr/bin/env bash
# Live end-to-end demo: real exchange gateway -> outbox -> Kafka/Redpanda -> ledger worker -> loopdb.
#
#   1. gateway #1 starts with Kafka UNREACHABLE; orders still match, results pile up in its outbox
#   2. gateway #1 is killed with kill -9 (nothing flushed, no shutdown hook)
#   3. gateway #2 starts on the SAME outbox with Kafka reachable: the backlog is delivered,
#      then more orders are placed (new execution ids: the engine's id base is the start time)
#   4. the ledger worker settles everything into loopdb; the script checks that every
#      execution the gateway reported has exactly one journal entry and the invariants hold
#
# Needs: Java 21, curl, loopdb-server built (cargo build --release), the gateway packaged
# (cd exchange && mvn -pl gateway-quarkus -am package -DskipTests), ledger compiled,
# and a Kafka-compatible broker (default 127.0.0.1:19092, override with KAFKA=host:port).
# The packaged gateway runs the prod profile: API-key auth and the pre-trade call to the
# back-office are switched off here because this demo starts neither a key store nor back-office.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KAFKA="${KAFKA:-127.0.0.1:19092}"
MVN="${MVN:-mvn}"
HTTP_PORT="${HTTP_PORT:-18080}"
DB_PORT="${DB_PORT:-15433}"
PAIRS="${PAIRS:-20}"
RUN="demo$(date +%s)"
WORK="$(mktemp -d)"
DB="jdbc:postgresql://127.0.0.1:${DB_PORT}/ledger"
TOPIC="trading-executions-${RUN}"
GATEWAY_JAR="$ROOT/exchange/gateway-quarkus/target/quarkus-app/quarkus-run.jar"

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) SEP=';'; EXE=.exe ;;
  *) SEP=':'; EXE= ;;
esac
LOOPDB="${LOOPDB_SERVER:-$ROOT/loopdb/target/release/loopdb-server$EXE}"
for f in "$LOOPDB" "$GATEWAY_JAR"; do
  [[ -f "$f" ]] || { echo "missing $f (see the header of this script)"; exit 2; }
done

PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done
  echo "work dir kept for inspection: $WORK"
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }

wait_http() {  # url, seconds
  for _ in $(seq $(( $2 * 5 ))); do
    curl -fs -o /dev/null "$1" && return 0
    sleep 0.2
  done
  echo "timeout waiting for $1"; return 1
}

start_gateway() {  # kafka bootstrap, log file
  java -Dquarkus.http.port="$HTTP_PORT" \
       -Dgateway.kafka.enabled=true \
       -Dgateway.kafka.bootstrap-servers="$1" \
       -Dgateway.kafka.outbox-dir="$WORK/outbox" \
       -Dgateway.kafka.executions-topic="$TOPIC" \
       -Dgateway.kafka.order-results-topic="trading-order-results-${RUN}" \
       -Dgateway.websocket.enabled=false        -Dgateway.auth.enabled=false        -Dgateway.pretrade.enabled=false \
       -jar "$GATEWAY_JAR" > "$2" 2>&1 &
  GATEWAY_PID=$!
  PIDS+=("$GATEWAY_PID")
  wait_http "http://127.0.0.1:${HTTP_PORT}/q/health/ready" 60
}

EXECUTIONS=0
place_pairs() {  # tag, count: seller (1|3) rests a sell, buyer (2|4) crosses it -> one execution each
  for i in $(seq "$2"); do
    local seller=$(( i % 2 == 0 ? 1 : 3 )) buyer=$(( i % 2 == 0 ? 2 : 4 ))
    local qty=$(( 1 + i % 5 )) price=$(( 100 + i % 7 ))
    for leg in "SELL $seller" "BUY $buyer"; do
      set -- $leg
      curl -fs -X POST "http://127.0.0.1:${HTTP_PORT}/api/v1/orders" \
        -H 'Content-Type: application/json' \
        -d "{\"clientOrderId\":\"$1-$RUN-$TAG-$i\",\"accountId\":$2,\"symbol\":\"ACME\",\"side\":\"$1\",\"price\":$price,\"quantity\":$qty}" \
        > "$WORK/resp.json" || { echo "order rejected by the gateway:"; cat "$WORK/resp.json"; exit 1; }
      local n
      n=$( { grep -o '"executionId"' "$WORK/resp.json" || true; } | wc -l | tr -d ' ')
      EXECUTIONS=$(( EXECUTIONS + n ))
    done
  done
}

step "ledger classpath"
( cd "$ROOT/ledger" && "$MVN" -B -q -ntp dependency:build-classpath \
    -Dmdep.outputFile="$WORK/cp.txt" -Dmdep.includeScope=runtime )
CLASSES="$ROOT/ledger/target/classes"
[[ "$SEP" == ';' ]] && CLASSES="$(cygpath -w "$CLASSES")"   # java.exe reads a Windows path list
CP="${CLASSES}${SEP}$(cat "$WORK/cp.txt")"
ledger() { java -cp "$CP" dev.ledgerline.Main "$@"; }

step "loopdb on :$DB_PORT"
"$LOOPDB" --data "$WORK/ledger.db" --listen "127.0.0.1:${DB_PORT}" > "$WORK/loopdb.log" 2>&1 &
PIDS+=($!)
sleep 1

step "fund accounts 1-4 (USD 10,000,000 and ACME 1,000 each)"
ledger fund --db "$DB" --accounts 1-4 --usd 10000000 --asset ACME:1000

step "gateway #1, Kafka UNREACHABLE (127.0.0.1:1): orders match, results wait in the outbox"
start_gateway 127.0.0.1:1 "$WORK/gateway1.log"
TAG=a place_pairs a "$PAIRS"
echo "executions so far: $EXECUTIONS"
sleep 1
ls -l "$WORK/outbox"

step "kill -9 gateway #1"
kill -9 "$GATEWAY_PID"
sleep 1

step "ledger worker (Kafka $KAFKA, topic $TOPIC)"
# java directly, not the ledger() function: a backgrounded function is a subshell, and
# killing the subshell's pid would leave the JVM running.
java -cp "$CP" dev.ledgerline.Main settle --bus "kafka://$KAFKA" --db "$DB" --topic "$TOPIC"   --group "$RUN" --batch 50 \
  > "$WORK/settle.log" 2>&1 &
PIDS+=($!)

step "gateway #2 on the same outbox, Kafka reachable"
start_gateway "$KAFKA" "$WORK/gateway2.log"
grep -h "Outbox recovered" "$WORK/gateway2.log" || echo "(no recovery line in the gateway log)"
TAG=b place_pairs b "$PAIRS"
echo "executions reported by the gateway: $EXECUTIONS"

step "waiting for the ledger to settle $EXECUTIONS executions"
for _ in $(seq 150); do
  OUT="$(ledger report --db "$DB" --accounts 1-4 --asset ACME 2>/dev/null || true)"
  TRADE=$(sed -n 's/^journal: TRADE=\([0-9]*\) REJECTED=\([0-9]*\)$/\1 \2/p' <<< "$OUT")
  read -r T R <<< "${TRADE:-0 0}"
  (( T + R >= EXECUTIONS )) && break
  sleep 0.2
done
echo "$OUT"
tail -1 "$WORK/settle.log"

step "result"
if (( T + R == EXECUTIONS )) && grep -q "invariants: OK" <<< "$OUT"; then
  echo "OK: $EXECUTIONS executions from two gateway lifetimes (one killed while Kafka was down)"
  echo "    are in the ledger exactly once; invariants hold."
else
  echo "FAIL: gateway reported $EXECUTIONS executions, ledger has TRADE=$T REJECTED=$R"
  exit 1
fi
