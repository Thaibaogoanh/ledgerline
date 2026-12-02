"""Minimal PostgreSQL wire-protocol client (simple query only), stdlib only.

Used by the differential test, and as a tiny `psql` replacement:

    py -3 tools/pgclient.py --port 5433
    loopdb> SELECT 1;
"""

import argparse
import socket
import struct


class PgError(Exception):
    def __init__(self, fields):
        self.code = fields.get("C", "")
        self.message = fields.get("M", "")
        self.detail = fields.get("D")
        super().__init__(f"{self.code}: {self.message}")


class Result:
    def __init__(self):
        self.columns = []  # [(name, type_oid)]
        self.rows = []  # [[str | None]]
        self.tag = None


class Client:
    def __init__(self, host="127.0.0.1", port=5433, user="loopdb"):
        self.sock = socket.create_connection((host, port))
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = b""
        params = b"user\0" + user.encode() + b"\0\0"
        body = struct.pack("!i", 196608) + params
        self.sock.sendall(struct.pack("!i", len(body) + 4) + body)
        self.status = None
        self.server = {}
        while True:
            tag, payload = self._recv()
            if tag == b"S":
                k, v, _ = payload.split(b"\0", 2)
                self.server[k.decode()] = v.decode()
            elif tag == b"E":
                raise PgError(_fields(payload))
            elif tag == b"Z":
                self.status = payload.decode()
                return

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("server closed the connection")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _recv(self):
        tag = self._read(1)
        (length,) = struct.unpack("!i", self._read(4))
        return tag, self._read(length - 4)

    def query(self, sql):
        """Run a (possibly multi-statement) string; return list of Result.
        Raises PgError for the first failing statement."""
        body = sql.encode() + b"\0"
        self.sock.sendall(b"Q" + struct.pack("!i", len(body) + 4) + body)
        results, cur, error = [], Result(), None
        while True:
            tag, p = self._recv()
            if tag == b"T":
                (n,) = struct.unpack("!h", p[:2])
                pos = 2
                for _ in range(n):
                    end = p.index(b"\0", pos)
                    name = p[pos:end].decode()
                    pos = end + 1
                    oid = struct.unpack("!i", p[pos + 6 : pos + 10])[0]
                    pos += 18
                    cur.columns.append((name, oid))
            elif tag == b"D":
                (n,) = struct.unpack("!h", p[:2])
                pos, row = 2, []
                for _ in range(n):
                    (ln,) = struct.unpack("!i", p[pos : pos + 4])
                    pos += 4
                    if ln < 0:
                        row.append(None)
                    else:
                        row.append(p[pos : pos + ln].decode())
                        pos += ln
                cur.rows.append(row)
            elif tag in (b"C", b"I"):
                cur.tag = p[:-1].decode() if tag == b"C" else "EMPTY"
                results.append(cur)
                cur = Result()
            elif tag == b"E":
                error = PgError(_fields(p))
            elif tag == b"N":
                pass
            elif tag == b"Z":
                self.status = p.decode()
                if error:
                    raise error
                return results

    def close(self):
        try:
            self.sock.sendall(b"X" + struct.pack("!i", 4))
        finally:
            self.sock.close()


def _fields(payload):
    out = {}
    for part in payload.split(b"\0"):
        if part:
            out[chr(part[0])] = part[1:].decode(errors="replace")
    return out


def _print(res):
    if not res.columns:
        print(res.tag)
        return
    names = [c[0] for c in res.columns]
    cells = [["NULL" if v is None else v for v in r] for r in res.rows]
    widths = [max([len(n)] + [len(r[i]) for r in cells]) for i, n in enumerate(names)]
    print(" | ".join(n.ljust(w) for n, w in zip(names, widths)))
    print("-+-".join("-" * w for w in widths))
    for r in cells:
        print(" | ".join(v.ljust(w) for v, w in zip(r, widths)))
    print(f"({len(cells)} rows)  {res.tag}")


def main():
    ap = argparse.ArgumentParser(description="tiny psql for loopdb")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=5433)
    ap.add_argument("-c", "--command", help="run one command and exit")
    a = ap.parse_args()
    c = Client(a.host, a.port)
    print(f"connected: server_version {c.server.get('server_version')}")
    run = [a.command] if a.command else None
    while True:
        if run is not None:
            if not run:
                break
            sql = run.pop()
        else:
            try:
                sql = input(f"loopdb{'*' if c.status == 'T' else '!' if c.status == 'E' else ''}> ")
            except EOFError:
                break
            if sql.strip() in ("\\q", "quit", "exit"):
                break
        try:
            for r in c.query(sql):
                _print(r)
        except PgError as e:
            print(f"ERROR {e.code}: {e.message}" + (f"\nDETAIL: {e.detail}" if e.detail else ""))
    c.close()


if __name__ == "__main__":
    main()
