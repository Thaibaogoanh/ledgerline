#!/usr/bin/env bash
# The real psql through loopdb-tls to loopdb-server: TLS with a verified
# certificate, then SCRAM. See docs/loopdb/15-tls.md.
#
#   bash tests/psql/tls_smoke.sh <loopdb-server's directory> <loopdb-tls binary>
#
# PSQL: command that runs psql (default: psql). PSQL_HOST: how psql reaches
# this machine (default: localhost). PSQL_CONTAINER: if psql runs inside
# that container, the CA files are copied into it. Locally, for example:
#   PSQL="docker exec -i -e PGPASSWORD ll-pg psql" PSQL_HOST=host.docker.internal \
#   PSQL_CONTAINER=ll-pg bash tests/psql/tls_smoke.sh target/release ./loopdb-tls
set -euo pipefail
cd "$(dirname "$0")/../.."
BIN="${1:-target/release}"
TLS_BIN="${2:?path to the loopdb-tls binary}"
PSQL="${PSQL:-psql}"
HOST="${PSQL_HOST:-localhost}"
DB_PORT="${DB_PORT:-5436}"
TRUST_PORT="${TRUST_PORT:-5437}"
TLS_PORT="${TLS_PORT:-5438}"
WORK="$(mktemp -d)"
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; rm -rf "$WORK"' EXIT

wait_for() { # wait_for <file> <text>
  for _ in $(seq 100); do grep -q "$2" "$1" 2>/dev/null && return 0; sleep 0.1; done
  echo "FAILED: no '$2' in $1:"; cat "$1"; exit 1
}
same() { # same <what> <expected> <actual>
  [ "$2" = "$3" ] || { printf 'FAILED: %s\nexpected: %s\nactual:   %s\n' "$1" "$2" "$3"; exit 1; }
  echo "ok: $1"
}
contains() { # contains <what> <needle> <haystack>
  case "$3" in *"$2"*) echo "ok: $1" ;; *) printf 'FAILED: %s\nwanted: %s\ngot: %s\n' "$1" "$2" "$3"; exit 1 ;; esac
}

# ---- a CA and a server certificate, made for this run only -------------
# (MSYS_NO_PATHCONV: Git Bash would rewrite "/CN=..." as a Windows path.)
cd "$WORK"
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out ca.key 2>/dev/null
MSYS_NO_PATHCONV=1 openssl req -x509 -new -key ca.key -subj "/CN=loopdb test CA" -days 1 -out ca.crt
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out server.key 2>/dev/null
MSYS_NO_PATHCONV=1 openssl req -new -key server.key -subj "/CN=$HOST" -out server.csr
printf 'subjectAltName=DNS:%s,DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' "$HOST" > ext
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 1 \
  -extfile ext -out server.crt 2>/dev/null
# A second, unrelated CA: what an impostor's certificate would chain to.
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out other.key 2>/dev/null
MSYS_NO_PATHCONV=1 openssl req -x509 -new -key other.key -subj "/CN=someone else" -days 1 -out other.crt
cd - >/dev/null
CA="$WORK/ca.crt"
OTHER="$WORK/other.crt"
if [ -n "${PSQL_CONTAINER:-}" ]; then
  docker cp "$CA" "$PSQL_CONTAINER:/tmp/loopdb-ca.crt" && CA=/tmp/loopdb-ca.crt
  docker cp "$OTHER" "$PSQL_CONTAINER:/tmp/loopdb-other.crt" && OTHER=/tmp/loopdb-other.crt
fi

# ---- loopdb-tls refuses to publish a server that has no passwords --------
"$BIN/loopdb-server" --data "$WORK/trust.db" --listen "127.0.0.1:$TRUST_PORT" > "$WORK/trust.log" 2>&1 &
PIDS+=($!)
wait_for "$WORK/trust.log" listening
out="$("$TLS_BIN" --listen "127.0.0.1:$TLS_PORT" --backend "127.0.0.1:$TRUST_PORT" \
  --cert "$WORK/server.crt" --key "$WORK/server.key" 2>&1 || true)"
contains "trust backend refused" "lets anyone in without a password" "$out"

# ---- the real setup -----------------------------------------------------
PGPASSWORD="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
export PGPASSWORD
printf '%s\n' "$PGPASSWORD" | "$BIN/loopdb-passwd" "$WORK/users.auth" app --superuser >/dev/null
"$BIN/loopdb-server" --data "$WORK/t.db" --auth-file "$WORK/users.auth" \
  --listen "127.0.0.1:$DB_PORT" > "$WORK/server.log" 2>&1 &
PIDS+=($!)
wait_for "$WORK/server.log" listening
"$TLS_BIN" --listen "0.0.0.0:$TLS_PORT" --backend "127.0.0.1:$DB_PORT" \
  --cert "$WORK/server.crt" --key "$WORK/server.key" > "$WORK/tls.log" 2>&1 &
PIDS+=($!)
wait_for "$WORK/tls.log" "loopdb-tls listening"

q() { # q <extra conninfo> <psql args...>
  local extra="$1"; shift
  # shellcheck disable=SC2086
  $PSQL "host=$HOST port=$TLS_PORT user=app dbname=ledger require_auth=scram-sha-256 $extra" \
    -X -w -At -v ON_ERROR_STOP=1 "$@" 2>&1 | tr -d '\r'
}

$PSQL --version
VERIFY="sslmode=verify-full sslrootcert=$CA"
same "query over verified TLS" "2" "$(q "$VERIFY" -c "SELECT 1 + 1")"
contains "the session is encrypted" "SSL connection (protocol: TLSv1.3" "$(q "$VERIFY" -c '\conninfo')"
q "$VERIFY" -c "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)" >/dev/null
same "write and read back" "INSERT 0 1" "$(q "$VERIFY" -c "INSERT INTO t VALUES (1, 'qua TLS')")"
same "unicode survives" "qua TLS" "$(q "$VERIFY" -c "SELECT v FROM t")"

contains "plaintext refused" "must use TLS" "$(q "sslmode=disable" -c "SELECT 1" || true)"
contains "impostor certificate refused" "certificate verify failed" \
  "$(q "sslmode=verify-full sslrootcert=$OTHER" -c "SELECT 1" || true)"
contains "wrong password refused" "password authentication failed" \
  "$(PGPASSWORD=wrong q "$VERIFY" -c "SELECT 1" || true)"
# TLS ends at loopdb-tls, so SCRAM cannot bind to it (SCRAM-SHA-256-PLUS).
contains "channel binding is not offered" "channel binding" \
  "$(q "$VERIFY channel_binding=require" -c "SELECT 1" || true)"

version="$($PSQL --version | grep -oE '[0-9]+' | head -1)"
if [ "$version" -ge 17 ]; then
  same "direct TLS (PostgreSQL 17 sslnegotiation=direct)" "3" \
    "$(q "$VERIFY sslnegotiation=direct" -c "SELECT 1 + 2")"
else
  echo "skip: direct TLS needs psql 17+, this is $version"
fi

# pgjdbc (what the ledger uses) through the same proxy, if a jar is given.
if [ -n "${PGJDBC_JAR:-}" ]; then
  CA_FILE="$WORK/ca.crt"
  command -v cygpath >/dev/null && CA_FILE="$(cygpath -m "$CA_FILE")"
  LOOPDB_USER=app LOOPDB_PASSWORD="$PGPASSWORD" \
    LOOPDB_JDBC_PARAMS="&sslmode=verify-full&sslrootcert=$CA_FILE" \
    java -cp "$PGJDBC_JAR" tests/jdbc/JdbcSmoke.java "$TLS_PORT"
  out="$(LOOPDB_USER=app LOOPDB_PASSWORD="$PGPASSWORD" LOOPDB_JDBC_PARAMS="&sslmode=verify-full&sslrootcert=$(cygpath -m "$WORK/other.crt" 2>/dev/null || echo "$WORK/other.crt")" \
    java -cp "$PGJDBC_JAR" tests/jdbc/JdbcSmoke.java "$TLS_PORT" 2>&1 || true)"
  contains "pgjdbc refuses an impostor certificate" "PKIX" "$out"
fi
echo "TLS PSQL OK"
