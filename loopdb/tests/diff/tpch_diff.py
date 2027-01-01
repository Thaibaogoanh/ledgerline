"""TPC-H answers: loopdb (over the PostgreSQL wire protocol) vs SQLite.

The same generated rows (examples/tpch.rs, scale factor --sf) go into
both; every query of tests/tpch_data/mod.rs, and a widened Q19 that
matches lines at small scale, must give the same rows in the same order.
With --runs N it also times each query in both (median of N).

    cargo build --release --bin loopdb-server --example tpch
    py -3 tests/diff/tpch_diff.py --server target/release/loopdb-server \
        --tpch target/release/examples/tpch --sf 0.01

docs/loopdb/23-tpch.md.
"""

import argparse
import os
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "tools"))
from pgclient import Client  # noqa: E402


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def norm(rows):
    return [tuple(None if v is None else str(v) for v in row) for row in rows]


def widened_q19(q):
    """Q19 with brand prefixes, larger sizes and the shipmode that exists
    ('AIR REG' is not one of the generated modes, as in TPC-H itself)."""
    for a, b in [
        ("p_brand = 'Brand#12'", "p_brand LIKE 'Brand#1%'"),
        ("p_brand = 'Brand#23'", "p_brand LIKE 'Brand#2%'"),
        ("p_brand = 'Brand#34'", "p_brand LIKE 'Brand#3%'"),
        ("p_size BETWEEN 1 AND 5", "p_size BETWEEN 1 AND 25"),
        ("p_size BETWEEN 1 AND 10", "p_size BETWEEN 1 AND 30"),
        ("p_size BETWEEN 1 AND 15", "p_size BETWEEN 1 AND 35"),
        ("'AIR', 'AIR REG'", "'AIR', 'REG AIR'"),
    ]:
        assert a in q, a
        q = q.replace(a, b)
    return q


def timed(f, runs):
    times, out = [], None
    for _ in range(runs):
        t = time.perf_counter()
        out = f()
        times.append((time.perf_counter() - t) * 1e3)
    return statistics.median(times), out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True, help="path to loopdb-server")
    ap.add_argument("--tpch", required=True, help="path to the tpch example binary")
    ap.add_argument("--sf", default="0.01")
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--cache-mib", default="1024", help="loopdb's page cache (SQLite runs in memory)")
    args = ap.parse_args()
    args.tpch, args.server = os.path.abspath(args.tpch), os.path.abspath(args.server)

    sql = subprocess.run([args.tpch, "sql", args.sf], check=True, capture_output=True, text=True).stdout
    statements = [s for s in sql.split(";\n") if s.strip()]
    lines = subprocess.run([args.tpch, "queries"], check=True, capture_output=True, text=True).stdout
    queries = [tuple(l.split("\t", 1)) for l in lines.splitlines() if l]
    queries.append(("Q19 widened", widened_q19(dict(queries)["Q19"])))

    lite = sqlite3.connect(":memory:", isolation_level=None)
    lite.execute("PRAGMA case_sensitive_like = ON")
    lite.execute("BEGIN")
    for s in statements:
        lite.execute(s)
    lite.execute("COMMIT")
    lite.execute("ANALYZE")

    work = tempfile.mkdtemp(prefix="tpch-diff-")
    port = free_port()
    proc = subprocess.Popen(
        [args.server, "--data", os.path.join(work, "h.db"), "--listen", f"127.0.0.1:{port}",
         "--cache-mib", args.cache_mib],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    try:
        proc.stdout.readline()  # "loopdb listening on ..."
        pg = Client(port=port)
        pg.query("BEGIN")
        for s in statements:
            pg.query(s)
        pg.query("COMMIT")
        pg.query("ANALYZE")
        print(f"scale factor {args.sf}: {len(statements)} statements loaded into both")
        print("| query | rows | loopdb ms | SQLite ms |")
        print("|---|---|---|---|")
        failed = False
        for name, q in queries:
            pg_ms, got = timed(lambda: norm(pg.query(q)[0].rows), args.runs)
            lite_ms, want = timed(lambda: norm(lite.execute(q).fetchall()), args.runs)
            if got != want:
                print(f"\nMISMATCH {name}\n  query : {q}\n  loopdb: {got[:5]}\n  sqlite: {want[:5]}")
                failed = True
                continue
            nulls = all(v is None for row in got for v in row)
            if not got or (nulls and name != "Q19"):
                print(f"\n{name} has no rows (or only NULL): the check means nothing")
                failed = True
            print(f"| {name} | {len(got)} | {pg_ms:.1f} | {lite_ms:.1f} |")
        pg.close()
        if failed:
            sys.exit(1)
        print(f"TPC-H OK: {len(queries)} queries matched SQLite {sqlite3.sqlite_version}")
    finally:
        proc.kill()
        proc.wait()


if __name__ == "__main__":
    main()
