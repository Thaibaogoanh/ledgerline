"""Differential test: loopdb (over the PostgreSQL wire protocol) vs SQLite.

Random data, random mutations and random queries from the subset of SQL
on which PostgreSQL and SQLite agree. Every query result is compared; the
first mismatch prints both results and the statement history to replay it.

    py -3 tests/diff/sqlite_diff.py --server target/release/loopdb-server --seeds 20

Why SQLite: it is the most tested SQL engine in existence, ships with
Python, and agrees with PostgreSQL on three-valued logic, integer
arithmetic, joins and aggregates. Known differences are avoided by
construction (see the comments in the generator).
"""

import argparse
import os
import random
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "tools"))
from pgclient import Client, PgError  # noqa: E402

SCHEMA = [
    "CREATE TABLE a (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, x BIGINT, s TEXT)",
    "CREATE TABLE b (id BIGINT PRIMARY KEY, a_id BIGINT, y BIGINT NOT NULL)",
    "CREATE INDEX a_g ON a (g)",
    "CREATE INDEX b_a ON b (a_id)",
]
WORDS = ["apple", "apricot", "banana", "berry", "cherry", "kiwi", "Kiwi", "lime", ""]


class Gen:
    def __init__(self, rng):
        self.r = rng

    def num(self):
        return self.r.randint(-20, 60)

    def text(self):
        return "NULL" if self.r.random() < 0.15 else "'" + self.r.choice(WORDS) + "'"

    def atom(self, t="a"):
        r = self.r
        k = r.randint(0, 9)
        if t == "b":
            col = r.choice(["b.id", "b.a_id", "b.y"])
            return f"{col} {r.choice(['=', '<>', '<', '<=', '>', '>='])} {self.num()}"
        if k <= 3:
            col = r.choice([f"{t}.id", f"{t}.g", f"{t}.x"])
            return f"{col} {r.choice(['=', '<>', '<', '<=', '>', '>='])} {self.num()}"
        if k == 4:
            return f"{t}.{r.choice(['x', 's'])} IS {r.choice(['', 'NOT '])}NULL"
        if k == 5:
            items = ", ".join(str(self.num()) for _ in range(r.randint(1, 4)))
            if r.random() < 0.3:
                items += ", NULL"  # NOT IN with NULL: 3-valued logic
            return f"{t}.{r.choice(['id', 'g', 'x'])} {r.choice(['', 'NOT '])}IN ({items})"
        if k == 6:
            lo = self.num()
            return f"{t}.{r.choice(['id', 'x'])} {r.choice(['', 'NOT '])}BETWEEN {lo} AND {lo + r.randint(0, 30)}"
        if k == 7:
            # Case-sensitive LIKE (SQLite: PRAGMA case_sensitive_like).
            return f"{t}.s {r.choice(['', 'NOT '])}LIKE '{r.choice(['%a%', 'b%', '%y', 'k_wi', '_', '%'])}'"
        if k == 8:
            return f"{t}.s {r.choice(['=', '<', '>'])} {self.text()}"
        # Arithmetic: only division by a non-zero constant (SQLite returns
        # NULL for x/0 where PostgreSQL raises).
        return f"({t}.x + {t}.g * {r.randint(-3, 3)}) % {r.randint(1, 7)} = {r.randint(0, 3)}"

    def pred(self, t="a", depth=0):
        r = self.r
        if depth > 2 or r.random() < 0.45:
            return self.atom(t)
        op = r.choice(["AND", "OR", "AND NOT"])
        return f"({self.pred(t, depth + 1)} {op} {self.pred(t, depth + 1)})"

    def mutation(self):
        r = self.r
        k = r.randint(0, 9)
        if k <= 4:
            rows = ", ".join(
                f"({r.randint(0, 80)}, {r.randint(0, 6)}, {'NULL' if r.random() < 0.2 else self.num()}, {self.text()})"
                for _ in range(r.randint(1, 5))
            )
            return f"INSERT INTO a VALUES {rows} ON CONFLICT DO NOTHING"
        if k <= 6:
            rows = ", ".join(
                f"({r.randint(0, 120)}, {r.choice(['NULL', str(r.randint(0, 80))])}, {self.num()})"
                for _ in range(r.randint(1, 5))
            )
            return f"INSERT INTO b VALUES {rows} ON CONFLICT DO NOTHING"
        if k == 7:
            return f"UPDATE a SET x = x + {r.randint(-5, 5)}, g = {r.randint(0, 6)} WHERE {self.pred()}"
        if k == 8:
            return f"DELETE FROM a WHERE {self.pred()}"
        return f"UPDATE b SET y = y * 2 - {r.randint(0, 9)} WHERE {self.pred('b')}"

    def query(self):
        """Returns (sql, ordered). Unordered results are compared as multisets."""
        r = self.r
        k = r.randint(0, 7)
        p = self.pred()
        if k == 0:
            return f"SELECT a.id, a.g, a.x, a.s FROM a WHERE {p}", False
        if k == 1:
            return (
                f"SELECT a.g, count(*), count(a.x), sum(a.x), min(a.s), max(a.x) FROM a WHERE {p} GROUP BY a.g",
                False,
            )
        if k == 2:
            return f"SELECT count(*), sum(a.x), min(a.id), max(a.s) FROM a WHERE {p}", False
        if k == 3:
            return f"SELECT a.id, b.id, b.y FROM a JOIN b ON b.a_id = a.id WHERE {p}", False
        if k == 4:
            return (
                f"SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.y > {self.num()} WHERE {p}",
                False,
            )
        if k == 5:
            n = r.randint(0, 10)
            return f"SELECT a.id, a.x FROM a WHERE {p} ORDER BY a.id LIMIT {n} OFFSET {r.randint(0, 3)}", True
        if k == 6:
            return (
                f"SELECT a.id, a.x + a.g * 2, a.x - 3, coalesce(a.s, 'none'), length(a.s), abs(a.x), "
                f"a.s || '-' || a.g FROM a WHERE {p}",
                False,
            )
        return (
            f"SELECT a.g, sum(a.x) FROM a WHERE {p} GROUP BY a.g HAVING count(*) > {r.randint(0, 3)} ORDER BY a.g",
            True,
        )


def norm(rows):
    return [tuple(None if v is None else str(v) for v in row) for row in rows]


def sort_key(row):
    return tuple(("", "") if v is None else ("x", v) for v in row)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run_seed(server_bin, seed, steps, workdir):
    rng = random.Random(seed)
    gen = Gen(rng)
    data = os.path.join(workdir, f"diff-{seed}.db")
    port = free_port()
    proc = subprocess.Popen(
        [server_bin, "--data", data, "--listen", f"127.0.0.1:{port}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    try:
        proc.stdout.readline()  # "loopdb listening on ..."
        pg = Client(port=port)
        lite = sqlite3.connect(":memory:", isolation_level=None)
        lite.execute("PRAGMA case_sensitive_like = ON")
        history = []
        for stmt in SCHEMA:
            pg.query(stmt)
            lite.execute(stmt)
            history.append(stmt)
        queries = 0
        for step in range(steps):
            if rng.random() < 0.4:
                sql = gen.mutation()
                history.append(sql)
                pg_err = lite_err = None
                try:
                    pg.query(sql)
                except PgError as e:
                    pg_err = e
                try:
                    lite.execute(sql)
                except sqlite3.Error as e:
                    lite_err = e
                if (pg_err is None) != (lite_err is None):
                    fail(seed, history, sql, f"loopdb error: {pg_err}", f"sqlite error: {lite_err}")
                continue
            sql, ordered = gen.query()
            queries += 1
            got = norm(pg.query(sql)[0].rows)
            want = norm(lite.execute(sql).fetchall())
            if not ordered:
                got.sort(key=sort_key)
                want.sort(key=sort_key)
            if got != want:
                fail(seed, history, sql, got, want)
        # Final full-table comparison.
        for t, cols in (("a", "id, g, x, s"), ("b", "id, a_id, y")):
            sql = f"SELECT {cols} FROM {t} ORDER BY id"
            got, want = norm(pg.query(sql)[0].rows), norm(lite.execute(sql).fetchall())
            if got != want:
                fail(seed, history, sql, got, want)
        pg.close()
        return queries, len(history)
    finally:
        proc.kill()
        proc.wait()


def fail(seed, history, sql, got, want):
    print(f"\nMISMATCH (seed {seed})\n  query : {sql}\n  loopdb: {got}\n  sqlite: {want}")
    print("  history (replay to reproduce):")
    for h in history[-40:]:
        print("   ", h + ";")
    sys.exit(1)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True, help="path to loopdb-server")
    ap.add_argument("--seeds", type=int, default=10)
    ap.add_argument("--steps", type=int, default=400)
    a = ap.parse_args()
    a.server = os.path.abspath(a.server)
    work = tempfile.mkdtemp(prefix="loopdb-diff-")
    total_q = total_m = 0
    try:
        for seed in range(1, a.seeds + 1):
            q, m = run_seed(a.server, seed, a.steps, work)
            total_q += q
            total_m += m
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print(f"differential OK: {a.seeds} seeds, {total_q} queries and {total_m} statements matched SQLite {sqlite3.sqlite_version}")


if __name__ == "__main__":
    main()
