"""Small end-to-end benchmark over the wire protocol (simple query).

    cargo build --release
    py -3 tools/bench_wire.py --server target/release/loopdb-server

Measures what a client actually experiences, including TCP round trips,
parsing, planning and fsync. Not a substitute for a careful benchmark
(phase 5), but enough to see the cost of one fsync per commit.
"""

import argparse
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(__file__))
from pgclient import Client  # noqa: E402


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--n", type=int, default=2000)
    a = ap.parse_args()
    work = tempfile.mkdtemp(prefix="loopdb-bench-")
    port = free_port()
    proc = subprocess.Popen(
        [os.path.abspath(a.server), "--data", os.path.join(work, "b.db"), "--listen", f"127.0.0.1:{port}"],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        proc.stdout.readline()
        c = Client(port=port)
        c.query("CREATE TABLE acct (id BIGINT PRIMARY KEY, owner TEXT, balance BIGINT)")

        n = a.n
        t = time.perf_counter()
        for i in range(n):
            c.query(f"INSERT INTO acct VALUES ({i}, 'user-{i}', 1000)")
        dt = time.perf_counter() - t
        print(f"autocommit INSERT      : {n / dt:8.0f} commits/s  ({dt / n * 1e6:6.0f} us each, 1 fsync per commit)")

        t = time.perf_counter()
        c.query("BEGIN")
        for i in range(n, 2 * n):
            c.query(f"INSERT INTO acct VALUES ({i}, 'user-{i}', 1000)")
        c.query("COMMIT")
        dt = time.perf_counter() - t
        print(f"INSERT in 1 transaction: {n / dt:8.0f} rows/s     ({dt / n * 1e6:6.0f} us each, 1 fsync total)")

        lat = []
        for i in range(n):
            t = time.perf_counter()
            c.query(f"SELECT balance FROM acct WHERE id = {(i * 7919) % (2 * n)}")
            lat.append(time.perf_counter() - t)
        lat.sort()
        print(
            f"point SELECT by key    : p50 {lat[len(lat) // 2] * 1e6:5.0f} us  p99 {lat[int(len(lat) * 0.99)] * 1e6:5.0f} us"
            f"  (round trip incl. TCP loopback)"
        )

        t = time.perf_counter()
        r = c.query("SELECT count(*), sum(balance) FROM acct")
        dt = time.perf_counter() - t
        print(f"full scan aggregate    : {2 * n} rows in {dt * 1e3:.1f} ms -> {r[0].rows[0]}")
        c.close()
    finally:
        proc.kill()
        proc.wait()


if __name__ == "__main__":
    main()
