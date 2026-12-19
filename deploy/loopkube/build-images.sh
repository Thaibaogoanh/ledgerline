#!/usr/bin/env bash
# Builds the loopbox images Ledgerline runs from on loopkube, into a store.
#
#   sudo env LOOPBOX=... STORE=/var/lib/loopbox \
#        LOOPDB_SERVER=.../loopdb-server LOOPDB_TLS=.../loopdb-tls \
#        LOOPMQ_BROKER=.../loopmq-broker \
#        [LEDGER_JARS=dir-of-jars JAVA_HOME=a-JDK-21] \
#        deploy/loopkube/build-images.sh
#
# Images (tags): ledgerline-loopdb, ledgerline-loopmq, and with LEDGER_JARS
# ledgerline-ledger.
#
# Each image is FROM scratch: the program, and the shared libraries `ldd`
# says it loads, copied at the same paths. No shell, no package manager,
# nothing to log in with. The libraries come from this machine, so the
# image is as reproducible as the machine is (see docs/ops/01).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
: "${LOOPBOX:?LOOPBOX: the loopbox binary}" "${STORE:?STORE: the loopbox image store}"
: "${LOOPDB_SERVER:?}" "${LOOPDB_TLS:?}" "${LOOPMQ_BROKER:?}"

work=$(mktemp -d "${TMPDIR:-/tmp}/ledgerline-images.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

# copy_libs FILE ROOT: the libraries FILE loads, at their paths under ROOT.
copy_libs() {
    local file=$1 root=$2 lib
    # "libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x...)" and
    # "/lib64/ld-linux-x86-64.so.2 (0x...)"; static binaries print
    # "not a dynamic executable" and need nothing.
    for lib in $(ldd "$file" 2>/dev/null | awk '$2 == "=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}'); do
        case $lib in "$root"/*) continue ;; esac # the JRE's own, already in place
        if [ ! -e "$root$lib" ]; then
            mkdir -p "$root$(dirname "$lib")"
            cp -L "$lib" "$root$lib"
        fi
    done
}

# context NAME: a fresh build context with the image's Boxfile and rootfs/.
context() {
    local dir="$work/$1"
    mkdir -p "$dir/rootfs/bin" "$dir/rootfs/tmp" "$dir/rootfs/data" "$dir/rootfs/secrets" "$dir/rootfs/etc"
    chmod 1777 "$dir/rootfs/tmp"
    cp "$here/images/$1/Boxfile" "$dir/Boxfile"
    echo "$dir"
}

build() { # NAME
    "$LOOPBOX" --store "$STORE" build -t "ledgerline-$1" "$work/$1" >/dev/null
    printf 'built ledgerline-%s (%s)\n' "$1" "$(du -sh "$work/$1/rootfs" | cut -f1)"
}

dir=$(context loopdb)
install -m 0755 "$LOOPDB_SERVER" "$dir/rootfs/bin/loopdb-server"
install -m 0755 "$LOOPDB_TLS" "$dir/rootfs/bin/loopdb-tls"
copy_libs "$dir/rootfs/bin/loopdb-server" "$dir/rootfs"
copy_libs "$dir/rootfs/bin/loopdb-tls" "$dir/rootfs"
build loopdb

dir=$(context loopmq)
install -m 0755 "$LOOPMQ_BROKER" "$dir/rootfs/bin/loopmq-broker"
copy_libs "$dir/rootfs/bin/loopmq-broker" "$dir/rootfs"
build loopmq

if [ -n "${LEDGER_JARS:-}" ]; then
    : "${JAVA_HOME:?JAVA_HOME: a JDK 21 with jlink}"
    dir=$(context ledger)
    mkdir -p "$dir/rootfs/app"
    cp "$LEDGER_JARS"/*.jar "$dir/rootfs/app/"
    # Only the modules the code uses (jdeps), plus what no static analysis
    # sees: elliptic-curve TLS for loopdb-tls's certificate.
    cp_jars=$(printf '%s:' "$dir"/rootfs/app/*.jar)
    # jdeps prints warnings (split packages, from a jar being both a
    # target and on the class path) on stdout too: the answer is the last
    # line, and it must look like a module list before jlink sees it.
    modules=$("$JAVA_HOME/bin/jdeps" --print-module-deps --ignore-missing-deps --multi-release 21 \
        --class-path "${cp_jars%:}" "$dir"/rootfs/app/*.jar | tail -n 1)
    [[ $modules =~ ^[a-z][a-z0-9.]*(,[a-z][a-z0-9.]*)*$ ]] || {
        echo "build-images: jdeps gave no module list: $modules" >&2; exit 1; }
    "$JAVA_HOME/bin/jlink" --add-modules "$modules,jdk.crypto.ec" \
        --strip-debug --no-header-files --no-man-pages --output "$dir/rootfs/jre"
    copy_libs "$dir/rootfs/jre/bin/java" "$dir/rootfs"
    while IFS= read -r so; do
        copy_libs "$so" "$dir/rootfs"
    done < <(find "$dir/rootfs/jre/lib" -name '*.so')
    printf 'JRE modules: %s,jdk.crypto.ec\n' "$modules"
    build ledger
fi
