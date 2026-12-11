#!/usr/bin/env bash
# The real psql against loopdb-server, logging in with SCRAM-SHA-256.
#
#   bash tests/psql/smoke.sh [path to loopdb-server's directory]
#
# PSQL: command that runs psql (default: psql). PSQL_HOST: how that command
# reaches this machine (default: 127.0.0.1; host.docker.internal from Docker).
set -euo pipefail
cd "$(dirname "$0")/../.."
BIN="${1:-target/release}"
PSQL="${PSQL:-psql}"
PORT="${PORT:-5434}"
WORK="$(mktemp -d)"
SERVER=""
trap '[ -z "$SERVER" ] || kill "$SERVER" 2>/dev/null || true; rm -rf "$WORK"' EXIT

# Generated per run: no password in the repository or on a command line.
PGPASSWORD="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
export PGPASSWORD
printf '%s\n' "$PGPASSWORD" | "$BIN/loopdb-passwd" "$WORK/users.auth" app --superuser >/dev/null
READER_PASSWORD="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
printf '%s\n' "$READER_PASSWORD" | "$BIN/loopdb-passwd" "$WORK/users.auth" reader >/dev/null
"$BIN/loopdb-server" --data "$WORK/t.db" --auth-file "$WORK/users.auth" \
  --listen "127.0.0.1:$PORT" > "$WORK/server.log" 2>&1 &
SERVER=$!
for _ in $(seq 100); do grep -q listening "$WORK/server.log" && break; sleep 0.1; done

q() { # q <user> <psql args...>
  local user="$1"; shift
  # require_auth: psql itself fails unless the server really asked for SCRAM.
  # shellcheck disable=SC2086
  $PSQL "host=${PSQL_HOST:-127.0.0.1} port=$PORT user=$user dbname=ledger sslmode=disable require_auth=scram-sha-256" \
    -X -At -v ON_ERROR_STOP=1 "$@" 2>&1 | tr -d '\r'
}
same() { # same <what> <expected> <actual>
  [ "$2" = "$3" ] || { printf 'FAILED: %s\nexpected: %s\nactual:   %s\n' "$1" "$2" "$3"; exit 1; }
  echo "ok: $1"
}

$PSQL --version
q app -c "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, ok BOOLEAN)" >/dev/null
same "insert"       "INSERT 0 2" "$(q app -c "INSERT INTO t VALUES (1, 'một', TRUE), (2, NULL, FALSE)")"
same "select"       $'1|một|t\n2||f' "$(q app -c "SELECT id, name, ok FROM t ORDER BY id")"
same "transaction"  $'BEGIN\nDELETE 2\nROLLBACK\n2' \
  "$(q app -c "BEGIN" -c "DELETE FROM t" -c "ROLLBACK" -c "SELECT count(*) FROM t")"
same "bound parameter" "một" "$(printf '%s\n' "SELECT name FROM t WHERE id = \$1 \\bind 1 \\g" | q app)"
out="$(q app -v VERBOSITY=verbose -c "INSERT INTO t VALUES (1, 'x', TRUE)" || true)"
case "$out" in *23505*) echo "ok: duplicate key is 23505" ;; *) echo "FAILED: $out"; exit 1 ;; esac

# Privileges: reader is not a superuser and starts with no grants.
same "reader is not a superuser" "off" "$(PGPASSWORD="$READER_PASSWORD" q reader -c "SHOW is_superuser")"
out="$(PGPASSWORD="$READER_PASSWORD" q reader -v VERBOSITY=verbose -c "SELECT * FROM t" || true)"
case "$out" in *42501*) echo "ok: no grant, no SELECT (42501)" ;; *) echo "FAILED: $out"; exit 1 ;; esac
same "grant" "GRANT" "$(q app -c "GRANT SELECT ON t TO reader")"
same "select after grant" "2" "$(PGPASSWORD="$READER_PASSWORD" q reader -c "SELECT count(*) FROM t")"
out="$(PGPASSWORD="$READER_PASSWORD" q reader -v VERBOSITY=verbose -c "DELETE FROM t" || true)"
case "$out" in *42501*) echo "ok: SELECT does not allow DELETE (42501)" ;; *) echo "FAILED: $out"; exit 1 ;; esac

out="$(q nobody -c "SELECT 1" || true)"
case "$out" in *"password authentication failed"*) echo "ok: unknown user refused" ;; *) echo "FAILED: $out"; exit 1 ;; esac
PGPASSWORD=wrong
out="$(q app -c "SELECT 1" || true)"
case "$out" in *"password authentication failed"*) echo "ok: wrong password refused" ;; *) echo "FAILED: $out"; exit 1 ;; esac
echo "PSQL OK"
