package pg

import (
	"context"
	"crypto/tls"
	"io"
	"net"
	"strings"
	"sync"
	"testing"
	"time"

	"loopkube/internal/testdb"
)

// RFC 7677 section 3, with its fixed client nonce.
func TestScramMatchesTheRFCExample(t *testing.T) {
	s := newScramWithNonce("user", "pencil", "rOprNGfwEbeRWgbNEkqO")
	if got := s.clientFirst(); got != "n,,n=user,r=rOprNGfwEbeRWgbNEkqO" {
		t.Fatalf("client-first %q", got)
	}
	final, err := s.clientFinal("r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096")
	if err != nil {
		t.Fatal(err)
	}
	want := "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
	if final != want {
		t.Fatalf("client-final\n got %q\nwant %q", final, want)
	}
	if err := s.verify("v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="); err != nil {
		t.Fatal(err)
	}
	if err := s.verify("v=AAAATRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="); err == nil {
		t.Fatal("a wrong server signature was accepted")
	}
}

func TestScramRefusesAWeakOrForeignServer(t *testing.T) {
	for _, first := range []string{
		"r=someoneelse,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096", // nonce not ours
		"r=abc,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",         // not extended
		"r=abcdef,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=1",         // cheap to brute-force
		"r=abcdef,s=!!!,i=4096",                           // bad salt
	} {
		s := newScramWithNonce("", "pw", "abc")
		if _, err := s.clientFinal(first); err == nil {
			t.Errorf("accepted %q", first)
		}
	}
}

var (
	admin = testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	app   = testdb.User{Name: "app", Password: "app pw with spaces"}
)

func connect(t *testing.T, addr string, u testdb.User) *Conn {
	t.Helper()
	c, err := Connect(context.Background(), Config{Addr: addr, User: u.Name, Password: u.Password})
	if err != nil {
		t.Fatalf("connect as %s: %v", u.Name, err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func exec(t *testing.T, c *Conn, sql string, args ...any) *Result {
	t.Helper()
	r, err := c.Exec(context.Background(), sql, args...)
	if err != nil {
		t.Fatalf("%s: %v", sql, err)
	}
	return r
}

func TestLoginQueriesAndErrors(t *testing.T) {
	db := testdb.Start(t, admin, app)
	ctx := context.Background()

	// Wrong password: refused with 28P01, nothing leaks into the error.
	_, err := Connect(ctx, Config{Addr: db.Addr, User: "app", Password: "wrong"})
	if !IsCode(err, "28P01") {
		t.Fatalf("wrong password: %v", err)
	}

	c := connect(t, db.Addr, admin)
	exec(t, c, "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT, n BIGINT, b BOOLEAN)")
	// Parameters go as text, never through the SQL parser: quotes,
	// semicolons and non-ASCII arrive unchanged; nil is NULL.
	tricky := "it's; DROP TABLE kv; -- ½ 日本"
	r := exec(t, c, "INSERT INTO kv VALUES ($1, $2, $3, $4) RETURNING n",
		"a", tricky, int64(-9007199254740993), true)
	if r.Affected() != 1 || *r.Rows[0][0] != "-9007199254740993" {
		t.Fatalf("insert: %+v", r)
	}
	exec(t, c, "INSERT INTO kv VALUES ($1, $2, $3, $4)", "b", nil, 7, false)
	r = exec(t, c, "SELECT k, v, n, b FROM kv ORDER BY k")
	if strings.Join(r.Columns, ",") != "k,v,n,b" || len(r.Rows) != 2 {
		t.Fatalf("select: %+v", r)
	}
	if *r.Rows[0][1] != tricky || r.Rows[1][1] != nil || *r.Rows[1][3] != "f" {
		t.Fatalf("values: %q %v %q", *r.Rows[0][1], r.Rows[1][1], *r.Rows[1][3])
	}

	// A server error is returned, and the connection stays usable.
	_, err = c.Exec(ctx, "INSERT INTO kv VALUES ($1, $2, $3, $4)", "a", "dup", 1, true)
	if !IsCode(err, "23505") {
		t.Fatalf("duplicate: %v", err)
	}
	if c.Broken() {
		t.Fatal("a server error broke the connection")
	}
	exec(t, c, "SELECT 1")

	// Transactions: a rollback leaves nothing behind.
	exec(t, c, "BEGIN")
	if !c.InTransaction() {
		t.Fatal("not in a transaction after BEGIN")
	}
	exec(t, c, "UPDATE kv SET n = 0")
	exec(t, c, "ROLLBACK")
	r = exec(t, c, "SELECT n FROM kv WHERE k = $1", "b")
	if *r.Rows[0][0] != "7" || c.InTransaction() {
		t.Fatalf("rollback did not undo: %v", *r.Rows[0][0])
	}

	// The unprivileged user sees only what it was granted.
	u := connect(t, db.Addr, app)
	if _, err := u.Exec(ctx, "SELECT k FROM kv"); !IsCode(err, "42501") {
		t.Fatalf("app read without a grant: %v", err)
	}
	exec(t, c, "GRANT SELECT ON kv TO app")
	exec(t, u, "SELECT k FROM kv")
	if _, err := u.Exec(ctx, "DELETE FROM kv"); !IsCode(err, "42501") {
		t.Fatalf("app deleted with only SELECT: %v", err)
	}
}

func TestATrustServerIsRefusedWhenAPasswordIsExpected(t *testing.T) {
	db := testdb.Start(t) // no auth file: trust
	_, err := Connect(context.Background(), Config{Addr: db.Addr, User: "admin", Password: "x"})
	if err == nil || !strings.Contains(err.Error(), "trust") {
		t.Fatalf("logged in to a server that never checked the password: %v", err)
	}
}

func TestTLSThroughLoopdbTLS(t *testing.T) {
	db := testdb.Start(t, admin)
	db.StartTLS()
	ctx := context.Background()
	c, err := Connect(ctx, Config{Addr: db.TLSAddr, User: admin.Name, Password: admin.Password, TLS: db.TLS})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	exec(t, c, "SELECT 1")

	// TLS asked of a server without it: refused, not downgraded.
	if _, err := Connect(ctx, Config{Addr: db.Addr, User: admin.Name, Password: admin.Password, TLS: db.TLS}); err == nil {
		t.Fatal("TLS was silently dropped")
	}
	// A certificate the client does not trust: refused.
	other := testdb.Start(t, admin)
	other.StartTLS()
	if _, err := Connect(ctx, Config{Addr: other.TLSAddr, User: admin.Name, Password: admin.Password, TLS: db.TLS}); err == nil {
		t.Fatal("an untrusted certificate was accepted")
	}
}

func TestADeadServerBreaksTheConnectionCleanly(t *testing.T) {
	db := testdb.Start(t, admin)
	c := connect(t, db.Addr, admin)
	exec(t, c, "SELECT 1")
	db.Stop()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if _, err := c.Exec(ctx, "SELECT 1"); err == nil {
		t.Fatal("a query on a dead server succeeded")
	}
	if !c.Broken() {
		t.Fatal("connection not marked broken")
	}
	if _, err := c.Exec(ctx, "SELECT 1"); err == nil {
		t.Fatal("a broken connection was reused")
	}
}

func TestConnectionsAreIndependent(t *testing.T) {
	db := testdb.Start(t, admin)
	setup := connect(t, db.Addr, admin)
	exec(t, setup, "CREATE TABLE counter (id BIGINT PRIMARY KEY, v BIGINT)")
	exec(t, setup, "INSERT INTO counter VALUES (1, 0)")
	var wg sync.WaitGroup
	for w := 0; w < 4; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			c, err := Connect(context.Background(), Config{Addr: db.Addr, User: admin.Name, Password: admin.Password})
			if err != nil {
				t.Error(err)
				return
			}
			defer c.Close()
			for i := 0; i < 50; i++ {
				if _, err := c.Exec(context.Background(), "UPDATE counter SET v = v + 1 WHERE id = 1"); err != nil {
					t.Error(err)
					return
				}
			}
		}()
	}
	wg.Wait()
	r := exec(t, setup, "SELECT v FROM counter")
	if *r.Rows[0][0] != "200" {
		t.Fatalf("lost updates: %s", *r.Rows[0][0])
	}
}

// A man in the middle answers the SSLRequest with 'S' and appends
// plaintext of its own; the client must not read it (CVE-2021-23222).
func TestDataInjectedAfterTheTLSAnswerIsRefused(t *testing.T) {
	for _, c := range []struct {
		answer string
		want   string
	}{
		{"S" + "R\x00\x00\x00\x08\x00\x00\x00\x00", "unexpected data"},
		{"N", "refused TLS"},
	} {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		go func() {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
			io.ReadFull(conn, make([]byte, 8)) // SSLRequest
			conn.Write([]byte(c.answer))       // one write: lands in one read
			io.Copy(io.Discard, conn)
		}()
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_, err = Connect(ctx, Config{Addr: ln.Addr().String(), User: "u", Password: "p", TLS: &tls.Config{ServerName: "localhost"}})
		cancel()
		ln.Close()
		if err == nil || !strings.Contains(err.Error(), c.want) {
			t.Errorf("answer %q: %v, want %q", c.answer, err, c.want)
		}
	}
}
