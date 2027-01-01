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
import re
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
        k = r.randint(0, 10)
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
        if k == 9:
            # CASE (docs/loopdb/23): searched and simple, NULL conditions,
            # no ELSE (NULL), one type in every branch.
            n = self.num()
            return r.choice([
                f"CASE WHEN {self.atom(t)} THEN {t}.x ELSE {t}.g END > {n}",
                f"CASE WHEN {t}.x > {n} THEN 'hi' WHEN {t}.x < 0 THEN 'lo' END = 'hi'",
                f"CASE {t}.g WHEN 1 THEN {t}.s WHEN 2 THEN 'kiwi' ELSE NULL END {r.choice(['=', '<>'])} {self.text()}",
                f"CASE WHEN {t}.s IS NULL THEN FALSE ELSE {t}.x >= {n} END",
            ])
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
        k = r.randint(0, 29)
        p = self.pred()
        if k >= 26:
            return self.general_subquery_query(k, p)
        if k >= 24:
            return self.or_query(k, p)
        if k >= 20:
            return self.subquery_query(k, p)
        if k >= 16:
            return self.rewrite_query(k, p)
        if k >= 13:
            return self.reorder_query(k, p)
        if k >= 8:
            return self.join_query(k, p)
        if k == 0:
            return f"SELECT a.id, a.g, a.x, a.s FROM a WHERE {p}", False
        if k == 1:
            return (
                f"SELECT a.g, count(*), count(a.x), sum(a.x), min(a.s), max(a.x), count(DISTINCT a.x) "
                f"FROM a WHERE {p} GROUP BY a.g",
                False,
            )
        if k == 2:
            return f"SELECT count(*), sum(a.x), min(a.id), max(a.s), count(DISTINCT a.s) FROM a WHERE {p}", False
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
                f"a.s || '-' || a.g, substr(a.s, {r.randint(1, 3)}), "
                f"substr(a.s, {r.randint(1, 3)}, {r.randint(0, 3)}) FROM a WHERE {p}",
                False,
            )
        return (
            f"SELECT a.g, sum(a.x) FROM a WHERE {p} GROUP BY a.g HAVING count(*) > {r.randint(0, 3)} ORDER BY a.g",
            True,
        )


    def or_query(self, k, p):
        """ORs whose branches share a join condition or a filter (factored
        out) and have conditions on one table each (implied filters), as
        TPC-H Q19 (docs/loopdb/23)."""
        r = self.r
        join = ["b.a_id = a.id", "a.id = b.a_id"]
        branches = []
        for _ in range(r.randint(2, 3)):
            parts = [r.choice(join)] if r.random() < 0.85 else []
            parts.append(self.atom("a"))
            if r.random() < 0.7:
                parts.append(self.atom("b"))
            if r.random() < 0.3:
                parts.append("a.g < 4")  # common to some branches only
            r.shuffle(parts)
            branches.append("(" + " AND ".join(parts) + ")")
        w = " OR ".join(branches)
        if k == 24:
            return f"SELECT a.id, b.id FROM a, b WHERE ({w}) AND {p}", False
        return (
            f"SELECT a.g, sum(CASE WHEN b.y > {self.num()} THEN b.y ELSE 0 END), count(*) "
            f"FROM b JOIN a ON TRUE WHERE {w} GROUP BY a.g",
            False,
        )

    def join_query(self, k, p):
        """Joins the planner may run as nested loop, hash or merge join."""
        r = self.r
        if k == 8:
            # Unindexed key on both sides; `a.x` is nullable (NULL matches
            # nothing), duplicates on both sides.
            return f"SELECT a.id, b.id FROM a JOIN b ON b.y = a.x WHERE {p}", False
        if k == 9:
            # LEFT JOIN on a nullable key with an extra ON condition and a
            # WHERE on the inner side (filters after null-extension).
            return (
                f"SELECT a.id, b.id, b.y FROM a LEFT JOIN b ON b.y = a.g AND b.id > {self.num()} "
                f"WHERE {p} AND (b.y IS NULL OR b.y < {r.randint(0, 60)})",
                False,
            )
        if k == 10:
            # Text keys: self-join, '' and NULL among them.
            return f"SELECT a.id, c.id FROM a JOIN a c ON c.s = a.s WHERE {p}", False
        if k == 11:
            # Three tables, two keys from different levels.
            return (
                f"SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id JOIN a c ON c.g = b.y "
                f"AND c.x = a.x WHERE {p}",
                False,
            )
        # Ordered output over a join (merge join keeps the first table's
        # order); only non-NULL keys in ORDER BY (SQLite puts NULL first).
        n = r.randint(0, 15)
        return (
            f"SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id WHERE {p} ORDER BY a.id, b.id LIMIT {n}",
            True,
        )

    def reorder_query(self, k, p):
        """Joins written in a bad order: the planner may reorder them
        (docs/loopdb/19). `p` filters `a`, written last."""
        r = self.r
        if k == 13:
            return (
                f"SELECT b.id, c.id, a.id FROM b JOIN a c ON c.g = b.y JOIN a ON a.id = b.a_id WHERE {p}",
                False,
            )
        if k == 14:
            # Four tables; a count keeps the result small.
            return (
                f"SELECT count(*), sum(d.y), min(c.id) FROM b JOIN b d ON d.y = b.y "
                f"JOIN a c ON c.id = d.a_id JOIN a ON a.id = b.a_id WHERE {p}",
                False,
            )
        # A LEFT JOIN after the inner run: it stays last.
        return (
            f"SELECT b.id, a.id, c.id FROM b JOIN a ON a.id = b.a_id "
            f"LEFT JOIN a c ON c.g = b.y AND c.x > {self.num()} WHERE {p}",
            False,
        )

    def rewrite_query(self, k, p):
        """Queries the rewrites change (docs/loopdb/20): LEFT JOIN with a
        WHERE that may reject NULLs, equalities with constants, removable
        LEFT JOINs, constant conditions."""
        r = self.r
        if k == 16:
            w = r.choice([
                f"b.y > {self.num()}", "b.y IS NULL", "b.id IS NOT NULL", "coalesce(b.y, 0) = 0",
                "(b.y = a.g OR a.g = 1)", "NOT (b.y IS NULL)", f"b.y + 1 = {self.num()}",
            ])
            return f"SELECT a.id, b.id, b.y FROM a LEFT JOIN b ON b.a_id = a.id WHERE {w} AND {p}", False
        if k == 17:
            n = r.randint(0, 80)
            w = r.choice([f"a.id = {n}", f"b.a_id = {n}", f"b.a_id = {n} AND a.id = {r.randint(0, 80)}",
                          f"a.id = {n} AND a.g = a.id", f"a.x = {self.num()} AND b.y = a.x"])
            return f"SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id WHERE {w} AND {p}", False
        if k == 18:
            out = r.choice(["a.id, a.g", "a.id, c.g", "count(*)"])
            on = r.choice(["c.id = a.x", "c.id = a.x AND c.g > 2", "c.g = a.g"])
            return f"SELECT {out} FROM a LEFT JOIN a c ON {on} WHERE {p}", False
        c = r.choice(["1 = 1", "2 > 3", "NOT (1 = 2)", f"(a.g > {self.num()} OR TRUE)", f"(1 = 2 OR b.y > {self.num()})", f"(b.y < 3 AND FALSE)", "1 + 1 = 2"])
        if r.random() < 0.5:
            return f"SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id AND {c} WHERE {p}", False
        return f"SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND {c} WHERE {p}", False

    def subquery_query(self, k, p):
        """[NOT] IN and [NOT] EXISTS, run as semi- and anti-joins
        (docs/loopdb/21). NULLs on either side of NOT IN."""
        r = self.r
        neg = r.choice(["", "NOT "])
        if k == 20:
            # Nullable outer side (a.x), NOT NULL inner side (b.y).
            return f"SELECT a.id, a.x FROM a WHERE a.x {neg}IN (SELECT b.y FROM b WHERE {self.pred('b')}) AND {p}", False
        if k == 21:
            # Nullable inner side (b.a_id): NOT IN is never TRUE if a NULL
            # survives the subquery's WHERE.
            # `b.id` is unique: IN on it is an inner join (rewrite 6).
            inner = r.choice(["b.a_id", "b.a_id + 1", "b.y - b.a_id", "b.id"])
            return f"SELECT a.id FROM a WHERE a.g {neg}IN (SELECT {inner} FROM b WHERE {self.pred('b')}) AND {p}", False
        if k == 22:
            # Correlated, on the indexed key or not.
            corr = r.choice(["b.a_id = a.id", "b.y = a.x", "b.y = a.g + b.a_id", "b.y > a.x"])
            return (
                f"SELECT a.id, a.g FROM a WHERE {neg}EXISTS (SELECT 1 FROM b WHERE {corr} AND {self.pred('b')}) AND {p}",
                False,
            )
        w = r.choice([
            # A self-correlated subquery; an uncorrelated one.
            f"{neg}EXISTS (SELECT 1 FROM a c WHERE c.g = a.g AND c.id <> a.id AND {self.pred('c')})",
            f"{neg}EXISTS (SELECT 1 FROM b WHERE b.y > {self.num()})",
            # Over a join, correlated to the second table.
            f"{neg}EXISTS (SELECT 1 FROM a c WHERE c.x = b.y)",
            f"b.y {neg}IN (SELECT c.g FROM a c WHERE {self.pred('c')})",
        ])
        if "b." in w and not w.startswith(f"{neg}EXISTS (SELECT 1 FROM b"):
            join = r.choice(["JOIN", "LEFT JOIN"])
            return f"SELECT a.id, b.id FROM a {join} b ON b.a_id = a.id WHERE {w} AND {p}", False
        return f"SELECT a.id FROM a WHERE {w} AND {p}", False

    def general_subquery_query(self, k, p):
        """Subqueries the executor runs (docs/loopdb/24): scalar ones
        anywhere, correlated or not; IN and EXISTS that are not joins (in
        an OR, over GROUP BY); subqueries in FROM; WITH. Scalar subqueries
        are aggregates without GROUP BY, one row each: SQLite takes the
        first row of a longer one where PostgreSQL fails. No column lists
        on FROM subqueries (SQLite has none)."""
        r = self.r
        neg = r.choice(["", "NOT "])
        pb = self.pred("b")
        if k == 26:
            sub = r.choice([
                f"(SELECT count(*) FROM b WHERE b.a_id = a.id AND {pb})",
                f"(SELECT max(b.y) FROM b WHERE b.y < a.x)",
                f"(SELECT sum(b.y) FROM b WHERE b.a_id = a.g)",
                f"(SELECT min(c.x) FROM a c WHERE c.g = a.g AND c.id > a.id)",
                f"(SELECT count(*) FROM b WHERE {pb})",
            ])
            if r.random() < 0.5:
                return f"SELECT a.id, {sub} FROM a WHERE {p}", False
            op = r.choice(["=", "<", ">", "<>"])
            left = r.choice(["a.x", "a.g", "a.id"])
            return f"SELECT a.id, a.x FROM a WHERE {left} {op} {sub} AND {p}", False
        if k == 27:
            w = r.choice([
                # Over a grouped subquery: a hash set, NULLs from b.a_id.
                f"a.g {neg}IN (SELECT b.a_id FROM b WHERE {pb} GROUP BY b.a_id)",
                f"a.x {neg}IN (SELECT b.y FROM b GROUP BY b.y HAVING count(*) > {r.randint(0, 2)})",
                # A join: not one table, not unique (semi-join on a FROM
                # subquery, docs/loopdb/25).
                f"a.x {neg}IN (SELECT b.y FROM b JOIN b AS c ON c.a_id = b.a_id WHERE {pb})",
                # In an OR: not a join, correlated or not.
                f"(a.g = {r.randint(0, 6)} OR {neg}EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND {pb}))",
                f"(a.x IS NULL OR a.id {neg}IN (SELECT b.a_id FROM b WHERE b.y > a.g))",
                f"(a.g < 2 OR a.x {neg}IN (SELECT b.y FROM b WHERE {pb}))",
                f"{neg}EXISTS (SELECT count(*) FROM b WHERE b.a_id = a.id HAVING count(*) > 1)",
            ])
            return f"SELECT a.id FROM a WHERE {w} AND {p}", False
        if k == 28:
            q = r.randint(0, 2)
            if q == 0:
                return (
                    f"SELECT d.g, d.n, d.sx FROM (SELECT a.g, count(*) AS n, sum(a.x) AS sx FROM a WHERE {p} "
                    f"GROUP BY a.g) AS d WHERE d.n > {r.randint(0, 3)}",
                    False,
                )
            if q == 1:
                return (
                    f"SELECT a.id, d.c FROM a JOIN (SELECT b.a_id, count(*) AS c FROM b WHERE {pb} "
                    f"GROUP BY b.a_id) AS d ON d.a_id = a.id WHERE {p}",
                    False,
                )
            return (
                f"SELECT a.id, d.m FROM a LEFT JOIN (SELECT b.a_id, max(b.y) AS m FROM b WHERE {pb} "
                f"GROUP BY b.a_id) AS d ON d.a_id = a.g WHERE {p}",
                False,
            )
        q = r.randint(0, 2)
        if q == 0:
            return (
                f"WITH t AS (SELECT a.g, count(*) AS n FROM a WHERE {p} GROUP BY a.g) "
                f"SELECT t.g, t.n, u.n FROM t JOIN t AS u ON u.g = t.g + 1",
                False,
            )
        if q == 1:
            return f"WITH m AS (SELECT max(b.y) AS v FROM b WHERE {pb}) SELECT a.id FROM a, m WHERE a.x < m.v AND {p}", False
        # TPC-H Q15's shape: the rows with the largest total.
        return (
            f"WITH r (k, t) AS (SELECT b.a_id, sum(b.y) FROM b WHERE {pb} GROUP BY b.a_id) "
            f"SELECT a.id, r.t FROM a JOIN r ON r.k = a.id WHERE r.t = (SELECT max(t) FROM r)",
            False,
        )

    def planner_switch(self):
        """loopdb only: change which plans the planner may pick."""
        r = self.r
        if r.random() < 0.3:
            return "ANALYZE"
        if r.random() < 0.15:
            return f"SET join_collapse_limit = {r.choice([1, 2, 8])}"
        if r.random() < 0.15:
            return f"SET enable_rewrites = {r.choice(['on', 'off'])}"
        if r.random() < 0.2:
            return f"SET enable_vectorized = {r.choice(['on', 'off'])}"
        flag = r.choice(["enable_nestloop", "enable_hashjoin", "enable_mergejoin", "enable_seqscan", "enable_indexscan", "enable_sort"])
        return f"SET {flag} = {r.choice(['on', 'off'])}"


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


METHODS = ("Nested Loop", "Hash Join", "Hash Left Join", "Merge Join", "Merge Left Join")
methods = {m: 0 for m in METHODS}
SUBLINKS = ("Semi Join", "Anti Join")
sublinks = {m: 0 for m in SUBLINKS}
# Subqueries the executor ran (docs/loopdb/24), by EXPLAIN's SubPlan kind.
SUBPLANS = ("(scalar", "(EXISTS", "(IN", "(FROM")
subplans = {m: 0 for m in SUBPLANS}
# `x IN (SELECT ...)` run as a join with the subquery as a source.
in_joins = 0
reordered = 0
rewritten = 0
vectorized = 0
batched = 0

WRITTEN = re.compile(r"\b(?:FROM|JOIN) (\w+)(?: (?!ON\b|JOIN\b|LEFT\b|WHERE\b)(\w+))?")


def scan_order(plan_lines):
    """Aliases in the order EXPLAIN shows their scans: the join order."""
    out = []
    for line in plan_lines:
        l = line.lstrip("-> ")
        if l.startswith("Seq Scan on ") or l.startswith("Index Scan using "):
            label = l.split(" on ", 1)[1].split("  ")[0]
            out.append(label.split(" ")[-1])
    return out


def run_seed(server_bin, seed, steps, workdir):
    global reordered, rewritten, vectorized, batched, in_joins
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
        rewrites_off = False
        for step in range(steps):
            if rng.random() < 0.05:
                sql = gen.planner_switch()
                history.append(f"{sql}  -- loopdb only")
                pg.query(sql)
                if sql.startswith("SET enable_rewrites"):
                    rewrites_off = sql.endswith("off")
                continue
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
            # Which executor ran it (docs/loopdb/22): the EXPLAIN footer of
            # the query (its subplans' come after, indented).
            explained = [line for (line,) in pg.query("EXPLAIN " + sql)[0].rows]
            footer = next((x for x in explained if x.startswith("Execution:")), "")
            in_joins += any("Subquery Scan on ANY_subquery" in x for x in explained)
            for line in explained:
                if line.startswith("SubPlan ") or line.lstrip().startswith("SubPlan "):
                    for m in SUBPLANS:
                        if m in line:
                            subplans[m] += 1
            if footer.startswith("Execution: vectorized"):
                vectorized += 1
            elif footer.startswith("Execution: batched scans"):
                batched += 1  # a join whose leaf scans are batched (docs/loopdb/23)
            if " JOIN " in sql or "(SELECT" in sql:
                # Which join methods ran: a pass means little if one never did.
                plan = [line for (line,) in pg.query("EXPLAIN " + sql)[0].rows]
                for line in plan:
                    for m in METHODS:
                        if line.lstrip("-> ").startswith(m):
                            methods[m] += 1
                    for m in SUBLINKS:
                        if m in line:
                            sublinks[m] += 1
                written = [alias or table for table, alias in WRITTEN.findall(sql)]
                if scan_order(plan) != written:
                    reordered += 1
                # Did the rewrites change the plan? (Restores the switch.)
                pg.query("SET enable_rewrites = off")
                plain = [line for (line,) in pg.query("EXPLAIN " + sql)[0].rows]
                pg.query("SET enable_rewrites = " + ("off" if rewrites_off else "on"))
                if plain != plan:
                    rewritten += 1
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
    ap.add_argument("--require-all-joins", action="store_true", help="fail if a join method never ran")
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
    print("join methods used: " + ", ".join(f"{m} {n}" for m, n in methods.items()))
    print("subqueries run as: " + ", ".join(f"{m} {n}" for m, n in sublinks.items()))
    print("subplans run by the executor: " + ", ".join(f"{m[1:]} {n}" for m, n in subplans.items()))
    print(f"IN subqueries run as joins: {in_joins}")
    print(f"joins run in another order than written: {reordered}")
    print(f"join plans changed by the rewrites: {rewritten}")
    print(f"queries run by the vectorized executor: {vectorized}")
    print(f"joins with batched leaf scans: {batched}")
    if a.require_all_joins and not all(methods.values()):
        print("some join method was never used: the joins above prove nothing about it")
        sys.exit(1)
    if a.require_all_joins and not all(sublinks.values()):
        print("no semi- or no anti-join ran: the subqueries above prove nothing about it")
        sys.exit(1)
    if a.require_all_joins and not in_joins:
        print("no IN subquery ran as a join")
        sys.exit(1)
    if a.require_all_joins and not all(subplans.values()):
        print("some kind of subplan never ran: the subqueries above prove nothing about it")
        sys.exit(1)
    if a.require_all_joins and not reordered:
        print("no join was reordered: the joins above prove nothing about join order")
        sys.exit(1)
    if a.require_all_joins and not vectorized:
        print("no query ran vectorized: the results above prove nothing about it")
        sys.exit(1)
    if a.require_all_joins and not batched:
        print("no join had batched scans: the joins above prove nothing about them")
        sys.exit(1)
    if a.require_all_joins and not rewritten:
        print("no plan was rewritten: the joins above prove nothing about the rewrites")
        sys.exit(1)


if __name__ == "__main__":
    main()
