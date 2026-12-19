#!/usr/bin/env bash
# Ledgerline on loopkube, end to end, on one machine: a control plane over
# TLS (its own loopdb, API server, scheduler, controller manager), one node
# agent with bridge networking, and the manifests of deploy/loopkube/manifests
# applied with loopctl, stage by stage, the way an operator would:
#
#   10 data:    loopdb (loopdb-tls in front, one container) and loopmq, as
#               StatefulSets with volumes, behind Services
#   20 migrate: tables, and the worker account's rights, as the owner
#   30 fund:    deposits for accounts 1..20
#   40 app:     two settlement workers (a ReplicaSet) and a publisher of
#               2000 executions of seed 42
#   50 report:  exactly 2000 settled, ledger invariants hold
#
# Run as root, inside a private network namespace (the bridge and veths of
# the pods never touch the machine's own network):
#
#   sudo unshare -n sh -c 'ip link set lo up && exec deploy/loopkube/demo.sh'
#
# Binaries come from the environment: LOOPBOX, LOOPDB_SERVER, LOOPDB_PASSWD,
# LOOPDB_TLS, LOOPMQ_BROKER, LOOPKUBE_BIN (a directory with loopkube-apiserver,
# -scheduler, -controller-manager, -agent and loopctl), and for the ledger
# image LEDGER_JARS and JAVA_HOME. Without LEDGER_JARS only stage 10 runs.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
manifests=$here/manifests

[ "$(id -u)" = 0 ] || { echo "demo.sh: needs root (loopbox does)" >&2; exit 2; }
if [ "$(readlink /proc/self/ns/net)" = "$(readlink /proc/1/ns/net)" ]; then
    echo "demo.sh: refusing to run in the machine's own network namespace; use unshare -n (see the top of this file)" >&2
    exit 2
fi
: "${LOOPBOX:?}" "${LOOPDB_SERVER:?}" "${LOOPDB_PASSWD:?}" "${LOOPDB_TLS:?}" "${LOOPMQ_BROKER:?}" "${LOOPKUBE_BIN:?}"
for b in loopkube-apiserver loopkube-scheduler loopkube-controller-manager loopkube-agent loopctl; do
    [ -x "$LOOPKUBE_BIN/$b" ] || { echo "demo.sh: $LOOPKUBE_BIN/$b missing" >&2; exit 2; }
done
ledger=${LEDGER_JARS:+yes}

umask 077
work=$(mktemp -d /tmp/ledgerline-c1.XXXXXX)
# /run is a tmpfs: the agent writes secret volumes only to one, and the
# secrets this script generates stay off the disk too.
podroot=$(mktemp -d /run/ledgerline-c1-pods.XXXXXX)
secrets=$(mktemp -d /run/ledgerline-c1-secrets.XXXXXX)
lbroot=$work/loopbox
store=$work/store
pids=()

say() { printf '\n== %s\n' "$*"; }

cleanup() {
    status=$?
    set +e
    if [ $status -ne 0 ]; then
        say "FAILED (exit $status): pods and the logs of their containers"
        [ -n "${LOOPKUBE_TOKEN_FILE:-}" ] && ctl get pods -n ledgerline 2>&1
        [ -n "${LOOPKUBE_TOKEN_FILE:-}" ] && ctl get pods -n ledgerline -o json 2>/dev/null | python3 -c '
import json, sys
for o in json.load(sys.stdin)["items"]:
    s = o.get("status") or {}
    print(o["metadata"]["name"], s.get("phase"), s.get("reason"), s.get("message"))'
        for c in $("$LOOPBOX" --root "$lbroot" ps 2>/dev/null | awk 'NR > 1 {print $1}'); do
            echo "--- $c"; "$LOOPBOX" --root "$lbroot" logs "$c" 2>&1 | tail -20
        done
        for f in "$work"/*.log; do echo "--- $f"; tail -20 "$f"; done
    fi
    # The agent first, so it does not start what is being removed.
    for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done
    for p in "${pids[@]}"; do wait "$p" 2>/dev/null; done
    for c in $("$LOOPBOX" --root "$lbroot" ps 2>/dev/null | awk 'NR > 1 {print $1}'); do
        "$LOOPBOX" --root "$lbroot" delete --force "$c" >/dev/null 2>&1
    done
    rm -rf -- "$work" "$podroot" "$secrets"
    exit $status
}
trap cleanup EXIT

random() { head -c 24 /dev/urandom | base64 | tr -d '/+='; }

ctl() { "$LOOPKUBE_BIN/loopctl" "$@"; }

# pod_field NAME: "phase ready restarts reason" of a pod.
pod_field() {
    ctl get pod "$1" -n ledgerline -o json 2>/dev/null | python3 -c '
import json, sys
s = json.load(sys.stdin).get("status") or {}
print(s.get("phase", "-"), str(s.get("ready", False)).lower(), s.get("restartCount", 0), s.get("reason", "-"))' 2>/dev/null || echo "- false 0 -"
}

# wait_for NAME ready|Succeeded SECONDS
wait_for() {
    local name=$1 want=$2 limit=$3 t0=$SECONDS f
    while :; do
        read -r -a f <<<"$(pod_field "$name")"
        case $want in
            ready) [ "${f[1]}" = true ] && break ;;
            *) [ "${f[0]}" = "$want" ] && break ;;
        esac
        [ "${f[0]}" = Failed ] && { echo "pod $name failed: ${f[*]}" >&2; return 1; }
        if [ $((SECONDS - t0)) -ge "$limit" ]; then
            echo "pod $name: not $want after ${limit}s (phase ready restarts reason: ${f[*]})" >&2
            return 1
        fi
        sleep 0.5
    done
    printf '%-16s %s after %ss (restarts %s)\n' "$name" "$want" $((SECONDS - t0)) "${f[2]}"
}

say "images"
STORE=$store LOOPBOX=$LOOPBOX LOOPDB_SERVER=$LOOPDB_SERVER LOOPDB_TLS=$LOOPDB_TLS LOOPMQ_BROKER=$LOOPMQ_BROKER \
    LEDGER_JARS=${LEDGER_JARS:-} JAVA_HOME=${JAVA_HOME:-} "$here/build-images.sh"

say "control plane: its own loopdb, the API server over TLS, scheduler, controller manager"
random >"$work/cp-admin.pw"
random >"$work/cp-kube.pw"
"$LOOPDB_PASSWD" "$work/cp.auth" admin --superuser <"$work/cp-admin.pw" >/dev/null
"$LOOPDB_PASSWD" "$work/cp.auth" kube <"$work/cp-kube.pw" >/dev/null
"$LOOPDB_SERVER" --data "$work/cp.db" --auth-file "$work/cp.auth" --listen 127.0.0.1:16432 >"$work/cp-loopdb.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do (exec 3<>/dev/tcp/127.0.0.1/16432) 2>/dev/null && break; sleep 0.1; done
"$LOOPKUBE_BIN/loopkube-apiserver" init --dir "$work/pki" --san 127.0.0.1 --node node-1 >/dev/null
"$LOOPKUBE_BIN/loopkube-apiserver" migrate --db 127.0.0.1:16432 --admin-user admin \
    --admin-password-file "$work/cp-admin.pw" --api-user kube >/dev/null 2>&1
"$LOOPKUBE_BIN/loopkube-apiserver" serve --listen 127.0.0.1:6443 --db 127.0.0.1:16432 --db-user kube \
    --db-password-file "$work/cp-kube.pw" --tls-cert "$work/pki/apiserver.pem" --tls-key "$work/pki/apiserver-key.pem" \
    --tokens-file "$work/pki/tokens" >"$work/apiserver.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do grep -q "listening on" "$work/apiserver.log" && break; sleep 0.1; done
export LOOPKUBE_API=https://127.0.0.1:6443 LOOPKUBE_CA=$work/pki/ca.pem LOOPKUBE_TOKEN_FILE=$work/pki/token-admin
api=(--api "$LOOPKUBE_API" --ca "$LOOPKUBE_CA")
"$LOOPKUBE_BIN/loopkube-scheduler" "${api[@]}" --token-file "$work/pki/token-scheduler" --resync 300ms >"$work/scheduler.log" 2>&1 &
pids+=($!)
"$LOOPKUBE_BIN/loopkube-controller-manager" "${api[@]}" --token-file "$work/pki/token-controller" --resync 300ms >"$work/controller.log" 2>&1 &
pids+=($!)

say "node-1: agent on loopbox, bridge networking, service proxy on 10.88.0.1"
"$LOOPKUBE_BIN/loopkube-agent" "${api[@]}" --token-file "$work/pki/token-node-node-1" --node node-1 \
    --loopbox "$LOOPBOX" --root "$lbroot" --store "$store" --net bridge \
    --volume-root "$work/volumes" --pod-root "$podroot" --cpus 4 --memory 6g \
    --resync 300ms --heartbeat 1s --backoff-base 1s --backoff-max 10s >"$work/agent.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do ctl get nodes 2>/dev/null | grep -q 'node-1.*true' && break; sleep 0.2; done
ctl get nodes

say "secrets (generated here, applied, never printed)"
# Files on a tmpfs, mode 0600; the values go through stdin and files only,
# never an argument or an environment variable.
random >"$secrets/owner.pw"
random >"$secrets/worker.pw"
"$LOOPDB_PASSWD" "$secrets/users.auth" ledger_owner --superuser <"$secrets/owner.pw" >/dev/null
"$LOOPDB_PASSWD" "$secrets/users.auth" ledger_worker <"$secrets/worker.pw" >/dev/null
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj /CN=loopdb-ca \
    -keyout "$secrets/db-ca.key" -out "$secrets/db-ca.crt" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=loopdb \
    -keyout "$secrets/tls.key" -out "$secrets/tls.csr" 2>/dev/null
printf 'subjectAltName=DNS:loopdb,DNS:loopdb.ledgerline\nextendedKeyUsage=serverAuth\n' >"$secrets/tls.ext"
openssl x509 -req -in "$secrets/tls.csr" -CA "$secrets/db-ca.crt" -CAkey "$secrets/db-ca.key" -CAcreateserial \
    -days 30 -extfile "$secrets/tls.ext" -out "$secrets/tls.crt" 2>/dev/null
python3 - "$secrets" >"$secrets/secrets.json" <<'PY'
import json, os, sys
d = sys.argv[1]
read = lambda f: open(os.path.join(d, f)).read()
ns = {"namespace": "ledgerline"}
print(json.dumps([
    {"kind": "Secret", "metadata": {"name": "loopdb-server", **ns},
     "data": {"users.auth": read("users.auth"), "tls.crt": read("tls.crt"), "tls.key": read("tls.key")}},
    {"kind": "Secret", "metadata": {"name": "ledger-owner", **ns},
     "data": {"password": read("owner.pw"), "ca.crt": read("db-ca.crt")}},
    {"kind": "Secret", "metadata": {"name": "ledger-worker", **ns},
     "data": {"password": read("worker.pw"), "ca.crt": read("db-ca.crt")}},
]))
PY
ctl apply -f "$secrets/secrets.json"

say "10 data: loopdb behind loopdb-tls, loopmq"
ctl apply -f "$manifests/10-data.json"
wait_for loopdb-0 ready 120
wait_for loopmq-0 ready 120
ctl get svc -n ledgerline
ctl get endpoints -n ledgerline

# TLS is the only way in: plain text to loopdb-tls is refused, and loopdb
# itself (127.0.0.1:5433 of the container) is not reachable from outside.
db_ip=$(ctl get pod loopdb-0 -n ledgerline -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"]["podIP"])')
if (exec 3<>"/dev/tcp/$db_ip/5433") 2>/dev/null; then
    echo "loopdb's plain-text port answers from outside its container" >&2; exit 1
fi
echo "loopdb $db_ip:5433 (plain text) not reachable from the node: ok"

if [ -z "$ledger" ]; then
    say "no LEDGER_JARS: stopping after stage 10"
    exit 0
fi

say "20 migrate, 30 fund (one-shot pods, as the owner)"
ctl apply -f "$manifests/20-migrate.json"
wait_for ledger-migrate Succeeded 240
ctl apply -f "$manifests/30-fund.json"
wait_for ledger-fund Succeeded 240

say "40 app: two workers settle what the publisher sends"
ctl apply -f "$manifests/40-app.json"
wait_for ledger-publish Succeeded 300
ctl get rs -n ledgerline

say "50 report: every execution settled once, invariants hold"
ok=""
for attempt in $(seq 30); do
    ctl apply -f "$manifests/50-report.json" >/dev/null
    for _ in $(seq 240); do
        read -r -a f <<<"$(pod_field ledger-report)"
        case ${f[0]} in Succeeded | Failed) break ;; esac
        sleep 0.5
    done
    id=lk-$(ctl get pod ledger-report -n ledgerline -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["metadata"]["uid"])')
    if [ "${f[0]}" = Succeeded ]; then
        "$LOOPBOX" --root "$lbroot" logs "$id" | grep -E 'journal|invariants'
        ok=yes
        break
    fi
    echo "report $attempt: $("$LOOPBOX" --root "$lbroot" logs "$id" 2>&1 | grep -E 'journal|VIOLATED|expected' | tr '\n' ' ')"
    ctl delete pod ledger-report -n ledgerline >/dev/null
    sleep 2
done
[ -n "$ok" ] || { echo "the ledger never reached 2000 settled executions" >&2; exit 1; }

say "the passwords are in no process's command line or environment"
# The values are read from their files, so the checker's own command line
# holds none of them.
python3 - "$secrets/owner.pw" "$secrets/worker.pw" <<'PY'
import os, sys
values = [open(f, "rb").read().strip() for f in sys.argv[1:]]
n = 0
for pid in filter(str.isdigit, os.listdir("/proc")):
    for what in ("cmdline", "environ"):
        try:
            data = open(f"/proc/{pid}/{what}", "rb").read()
        except OSError:
            continue  # gone meanwhile
        if any(v in data for v in values):
            sys.exit(f"a password is in /proc/{pid}/{what}")
    n += 1
print(f"checked {n} processes: ok")
PY

say "done"
ctl get pods -n ledgerline
