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
#               3000 executions of seed 42, 100 a second
#   50 report:  exactly 3000 settled, none rejected, ledger invariants hold
#
# With CHAOS_SEED=N (and CHAOS_ROUNDS, default 3), stage 40 runs under
# faults: rounds of one of each (pod deleted, a process killed -9 inside its
# container, OOM, agent killed -9, the whole node lost, the API server or
# the control plane's loopdb killed -9), order, victims and pauses fixed by
# the seed. Meanwhile a monitor fails the run if two loopdb-server or two
# loopmq-broker processes ever run at once.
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
# Background processes by role, so chaos can kill and restart one of them.
declare -A pid=()

say() { printf '\n== %s\n' "$*"; }

cleanup() {
    status=$?
    set +e
    if [ $status -ne 0 ]; then
        say "FAILED (exit $status): pods and the logs of their containers"
        [ -n "${LOOPKUBE_TOKEN_FILE:-}" ] && ctl get pods -n ledgerline 2>&1
        [ -n "${LOOPKUBE_TOKEN_FILE:-}" ] && ctl get jobs -n ledgerline 2>&1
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
    # The chaos monitor and the agent first, so nothing starts what is
    # being removed.
    for r in monitor agent; do
        [ -n "${pid[$r]:-}" ] && { kill "${pid[$r]}"; wait "${pid[$r]}"; } 2>/dev/null
    done
    for p in "${pid[@]}"; do kill "$p" 2>/dev/null; done
    for p in "${pid[@]}"; do wait "$p" 2>/dev/null; done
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

# job_state NAME: "condition active succeeded failed" of a job.
job_state() {
    ctl get job "$1" -n ledgerline -o json 2>/dev/null | python3 -c '
import json, sys
s = json.load(sys.stdin).get("status") or {}
print(s.get("condition") or "-", s.get("active", 0), s.get("succeeded", 0), s.get("failed", 0))' 2>/dev/null || echo "- 0 0 0"
}

# wait_job NAME SECONDS: until the job is Complete; Failed is an error.
wait_job() {
    local name=$1 limit=$2 t0=$SECONDS f
    while :; do
        read -r -a f <<<"$(job_state "$name")"
        [ "${f[0]}" = Complete ] && break
        [ "${f[0]}" = Failed ] && { echo "job $name failed: ${f[*]}" >&2; return 1; }
        if [ $((SECONDS - t0)) -ge "$limit" ]; then
            echo "job $name: not Complete after ${limit}s (condition active succeeded failed: ${f[*]})" >&2
            return 1
        fi
        sleep 0.5
    done
    printf '%-16s Complete after %ss (pods: %s succeeded, %s failed)\n' "$name" $((SECONDS - t0)) "${f[2]}" "${f[3]}"
}

# job_pods NAME: the job's pods, oldest first, as "name uid phase".
job_pods() {
    ctl get pods -n ledgerline -o json 2>/dev/null | python3 -c '
import json, sys
pods = [o for o in json.load(sys.stdin)["items"]
        if any(r.get("kind") == "Job" and r.get("name") == sys.argv[1] for r in o["metadata"].get("ownerReferences") or [])]
for o in sorted(pods, key=lambda o: o["metadata"].get("creationTimestamp", "")):
    print(o["metadata"]["name"], o["metadata"]["uid"], (o.get("status") or {}).get("phase", "-"))' "$1"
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
# port_open PORT TENTHS: wait until 127.0.0.1:PORT accepts.
port_open() {
    for _ in $(seq "$2"); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 0.1; done
    return 1
}
start_cpdb() {
    "$LOOPDB_SERVER" --data "$work/cp.db" --auth-file "$work/cp.auth" --listen 127.0.0.1:16432 >>"$work/cp-loopdb.log" 2>&1 &
    pid[cpdb]=$!
    port_open 16432 100
}
start_apiserver() {
    "$LOOPKUBE_BIN/loopkube-apiserver" serve --listen 127.0.0.1:6443 --db 127.0.0.1:16432 --db-user kube \
        --db-password-file "$work/cp-kube.pw" --tls-cert "$work/pki/apiserver.pem" --tls-key "$work/pki/apiserver-key.pem" \
        --tokens-file "$work/pki/tokens" >>"$work/apiserver.log" 2>&1 &
    pid[apiserver]=$!
    port_open 6443 100
}
start_agent() {
    "$LOOPKUBE_BIN/loopkube-agent" "${api[@]}" --token-file "$work/pki/token-node-node-1" --node node-1 \
        --loopbox "$LOOPBOX" --root "$lbroot" --store "$store" --net bridge \
        --volume-root "$work/volumes" --pod-root "$podroot" --cpus 4 --memory 6g \
        --resync 300ms --heartbeat 1s --backoff-base 1s --backoff-max 10s >>"$work/agent.log" 2>&1 &
    pid[agent]=$!
}
start_cpdb
"$LOOPKUBE_BIN/loopkube-apiserver" init --dir "$work/pki" --san 127.0.0.1 --node node-1 >/dev/null
"$LOOPKUBE_BIN/loopkube-apiserver" migrate --db 127.0.0.1:16432 --admin-user admin \
    --admin-password-file "$work/cp-admin.pw" --api-user kube >/dev/null 2>&1
start_apiserver
export LOOPKUBE_API=https://127.0.0.1:6443 LOOPKUBE_CA=$work/pki/ca.pem LOOPKUBE_TOKEN_FILE=$work/pki/token-admin
api=(--api "$LOOPKUBE_API" --ca "$LOOPKUBE_CA")
"$LOOPKUBE_BIN/loopkube-scheduler" "${api[@]}" --token-file "$work/pki/token-scheduler" --resync 300ms >"$work/scheduler.log" 2>&1 &
pid[scheduler]=$!
# A node is NotReady 4 s after its last heartbeat (1 s apart), and its
# stateless pods are evicted 6 s later: short, so that chaos's node loss
# goes through the whole node lifecycle.
"$LOOPKUBE_BIN/loopkube-controller-manager" "${api[@]}" --token-file "$work/pki/token-controller" --resync 300ms \
    --lease-grace 4s --evict-after 6s >"$work/controller.log" 2>&1 &
pid[controller]=$!

say "node-1: agent on loopbox, bridge networking, service proxy on 10.88.0.1"
start_agent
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

# ---- chaos (CHAOS_SEED set): faults while executions are published and settled

cgroups=/sys/fs/cgroup/loopbox

# running_pods [REGEX]: "name uid" of the Running pods whose name matches.
running_pods() {
    ctl get pods -n ledgerline -o json 2>/dev/null | python3 -c '
import json, re, sys
for o in json.load(sys.stdin)["items"]:
    m = o["metadata"]
    if (o.get("status") or {}).get("phase") == "Running" and re.fullmatch(sys.argv[1], m["name"]):
        print(m["name"], m["uid"])' "${1:-.*}" 2>/dev/null | sort
}

# pick N REGEX: the (N mod count)-th Running pod matching REGEX, as "name uid";
# retried for 15 s, because the API may be down from the previous fault.
pick() {
    local n=$1 re=$2 lines i
    for _ in $(seq 30); do
        mapfile -t lines < <(running_pods "$re")
        if [ ${#lines[@]} -gt 0 ]; then echo "${lines[$((n % ${#lines[@]}))]}"; return 0; fi
        sleep 0.5
    done
    return 1
}

# procs_named CGROUP COMM: host pids of the processes called COMM in it.
procs_named() {
    local p
    for p in $(cat "$1/cgroup.procs" 2>/dev/null); do
        [ "$(cat "/proc/$p/comm" 2>/dev/null)" = "$2" ] && echo "$p"
    done
}

# One writer per store, ever: neither loopdb nor loopmq locks its data
# directory, so two copies of a StatefulSet pod running at once would both
# write. Sampled every 100 ms for the whole run.
monitor() {
    local comm n
    while :; do
        for comm in loopdb-server loopmq-broker; do
            n=$(cat "$cgroups"/lk-*/cgroup.procs 2>/dev/null | while read -r p; do cat "/proc/$p/comm" 2>/dev/null; done | grep -cx "$comm") || true
            if [ "$n" -gt 1 ]; then echo "$(date +%T.%N) $n x $comm" >>"$work/two-writers"; fi
        done
        sleep 0.1
    done
}

declare -A done_count=()
fault() {
    local kind=$1 n=$2 victim name uid cg p comm
    case $kind in
    delete-pod)
        # Every pod here has a controller that replaces it: the publisher
        # is a Job (a bare pod evicted from a lost node is gone for good:
        # the first chaos run lost its publisher that way).
        victim=$(pick "$n" 'loopdb-0|loopmq-0|ledger-worker-.*|ledger-publish-.*') || { echo "no running victim, skipped"; return 0; }
        read -r name uid <<<"$victim"
        ctl delete pod "$name" -n ledgerline >/dev/null 2>&1 || return 0
        echo "deleted pod $name"
        ;;
    kill-process)
        victim=$(pick "$n" 'loopdb-0|loopmq-0|ledger-worker-.*|ledger-publish-.*') || { echo "no running victim, skipped"; return 0; }
        read -r name uid <<<"$victim"
        cg=$cgroups/lk-$uid
        case $name in
            loopdb-0) comm=loopdb-server; [ $(((n / 7) % 2)) = 1 ] && comm=loopdb-tls ;;
            loopmq-0) comm=loopmq-broker ;;
            *) comm=java ;;
        esac
        p=$(procs_named "$cg" "$comm" | head -1) || true
        [ -n "$p" ] || { echo "kill-process: no $comm in $name yet, skipped"; return 0; }
        kill -9 "$p" 2>/dev/null || return 0
        echo "kill -9 $comm (host pid $p) in $name"
        ;;
    oom)
        victim=$(pick "$n" 'ledger-worker-.*|ledger-publish-.*') || { echo "no running victim, skipped"; return 0; }
        read -r name uid <<<"$victim"
        cg=$cgroups/lk-$uid
        # Below what a running JVM holds: the kernel reclaims, fails, and
        # OOM-kills inside the write.
        echo $((8 << 20)) >"$cg/memory.max" 2>/dev/null || return 0
        echo "memory.max of $name lowered to 8M: oom_kill=$(awk '$1 == "oom_kill" {print $2}' "$cg/memory.events" 2>/dev/null || echo gone)"
        ;;
    kill-agent)
        kill -9 "${pid[agent]}"; wait "${pid[agent]}" 2>/dev/null || true
        sleep "0.$(printf %03d $((n % 1000)))"
        start_agent
        echo "kill -9 agent, restarted"
        ;;
    node-loss)
        # The agent and every container at once (cgroup.kill: init and all
        # its children; the pods' network namespaces go with them). Down
        # for longer than lease-grace + evict-after.
        kill -9 "${pid[agent]}"; wait "${pid[agent]}" 2>/dev/null || true
        for cg in "$cgroups"/lk-*/; do echo 1 >"$cg/cgroup.kill" 2>/dev/null || true; done
        sleep 12
        echo "node-1 down for 12s: $(ctl get nodes 2>/dev/null | awk '$1 == "node-1" {print "ready=" $2}')"
        start_agent
        ;;
    control-plane)
        local role=apiserver
        [ $((n % 2)) = 1 ] && role=cpdb
        kill -9 "${pid[$role]}"; wait "${pid[$role]}" 2>/dev/null || true
        sleep "0.$(printf %03d $((n % 1000)))"
        "start_$role" || { echo "control plane: $role did not come back" >&2; return 1; }
        echo "kill -9 $role (control plane), restarted"
        ;;
    esac
    done_count[$kind]=$(( ${done_count[$kind]:-0} + 1 ))
}

chaos() {
    say "chaos, seed $CHAOS_SEED: ${CHAOS_ROUNDS:-3} rounds of every fault, in an order and with victims the seed fixes"
    monitor &
    pid[monitor]=$!
    local t0=$SECONDS kind n gap
    # Each round is one of each fault, shuffled; then a victim number and a pause.
    while read -r kind n gap; do
        printf '  t+%3ss %-13s ' $((SECONDS - t0)) "$kind"
        fault "$kind" "$n" </dev/null
        sleep "$((gap / 1000)).$(printf %03d $((gap % 1000)))"
    done < <(python3 - "$CHAOS_SEED" "${CHAOS_ROUNDS:-3}" <<'PY'
import random, sys
r = random.Random(int(sys.argv[1]))
kinds = ["delete-pod", "kill-process", "oom", "kill-agent", "node-loss", "control-plane"]
for _ in range(int(sys.argv[2])):
    r.shuffle(kinds)
    for k in kinds:
        print(k, r.randrange(1000), r.randint(1500, 4000))
PY
)
    printf '\nfaults done in %ss:' $((SECONDS - t0))
    for kind in delete-pod kill-process oom kill-agent node-loss control-plane; do
        printf ' %s=%s' "$kind" "${done_count[$kind]:-0}"
    done
    echo
}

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
    if [ -n "${CHAOS_SEED:-}" ]; then
        # The faults against the data stores alone: no ledger to check, but
        # the machinery (and the one-writer rule) is exercised.
        chaos
        wait_for loopdb-0 ready 180
        wait_for loopmq-0 ready 180
        kill "${pid[monitor]}"; wait "${pid[monitor]}" 2>/dev/null || true; unset 'pid[monitor]'
        [ ! -s "$work/two-writers" ] || { cat "$work/two-writers" >&2; exit 1; }
        echo "one loopdb-server and one loopmq-broker at most: ok"
    fi
    say "no LEDGER_JARS: stopping after stage 10"
    exit 0
fi

say "20 migrate, 30 fund (jobs, as the owner)"
ctl apply -f "$manifests/20-migrate.json"
wait_job ledger-migrate 240
ctl apply -f "$manifests/30-fund.json"
wait_job ledger-fund 240

say "40 app: two workers settle what the publisher sends"
ctl apply -f "$manifests/40-app.json"
if [ -n "${CHAOS_SEED:-}" ]; then
    chaos
    say "after the faults: everything comes back by itself"
    wait_for loopdb-0 ready 180
    wait_for loopmq-0 ready 180
fi
wait_job ledger-publish 600
echo "publisher pods: $(job_pods ledger-publish | awk '{printf "%s(%s) ", $1, $3}')"
for _ in $(seq 360); do ctl get rs ledger-worker -n ledgerline 2>/dev/null | grep -q ' 2/2 ' && break; sleep 0.5; done
ctl get rs -n ledgerline

say "50 report: every execution settled once, invariants hold"
ok=""
for attempt in $(seq 30); do
    ctl apply -f "$manifests/50-report.json" >/dev/null
    for _ in $(seq 240); do
        read -r -a f <<<"$(job_state ledger-report)"
        case ${f[0]} in Complete | Failed) break ;; esac
        sleep 0.5
    done
    # backoffLimit 0: one pod, and its log is the report.
    id=lk-$(job_pods ledger-report | awk 'NR == 1 {print $2}')
    if [ "${f[0]}" = Complete ]; then
        "$LOOPBOX" --root "$lbroot" logs "$id" | grep -E 'journal|invariants'
        ok=yes
        break
    fi
    echo "report $attempt: $("$LOOPBOX" --root "$lbroot" logs "$id" 2>&1 | grep -E 'journal|VIOLATED|expected' | tr '\n' ' ')"
    # Deleting the job deletes its pod (garbage collection by owner).
    ctl delete job ledger-report -n ledgerline >/dev/null
    for _ in $(seq 40); do [ -z "$(job_pods ledger-report)" ] && break; sleep 0.25; done
    sleep 2
done
[ -n "$ok" ] || { echo "the ledger never reached 3000 settled executions" >&2; exit 1; }
# Every account was funded far beyond what 3000 trades move: a rejection
# would mean a trade applied against a wrong balance.
"$LOOPBOX" --root "$lbroot" logs "$id" | grep -q 'REJECTED=0$' || { echo "trades were rejected" >&2; exit 1; }
if [ -n "${CHAOS_SEED:-}" ]; then
    kill "${pid[monitor]}"; wait "${pid[monitor]}" 2>/dev/null || true; unset 'pid[monitor]'
    if [ -s "$work/two-writers" ]; then
        echo "two writers on one store:" >&2; cat "$work/two-writers" >&2; exit 1
    fi
    echo "one loopdb-server and one loopmq-broker at most, sampled every 100 ms: ok"
fi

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
ctl get jobs -n ledgerline
ctl get pods -n ledgerline
