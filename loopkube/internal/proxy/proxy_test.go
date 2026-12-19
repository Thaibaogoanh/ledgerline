package proxy

import (
	"bufio"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log"
	"net"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

var ctx = context.Background()

func hash(s string) string { h := sha256.Sum256([]byte(s)); return hex.EncodeToString(h[:]) }

// cluster: loopdb and an API server; the test writes services and
// endpoints as admin, the proxy reads them as node n1.
func cluster(t *testing.T) (admin *client.Client, url string) {
	t.Helper()
	dbAdmin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	dbKube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, dbAdmin, dbKube)
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: dbAdmin.Name, Password: dbAdmin.Password}, dbKube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: dbKube.Name, Password: dbKube.Password}})
	t.Cleanup(st.Close)
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s node:n1\n", hash("admin-token"), hash("n1-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	return client.New(ts.URL, "admin-token"), ts.URL
}

func start(t *testing.T, url string) *Proxy {
	t.Helper()
	cfg := Config{Client: client.New(url, "n1-token"), Node: "n1", ListenIP: "127.0.0.1", Resync: 50 * time.Millisecond,
		DialTimeout: 500 * time.Millisecond, Log: log.New(io.Discard, "", 0)}
	if testing.Verbose() {
		cfg.Log = log.New(testWriter{t}, "proxy: ", log.Lmicroseconds)
	}
	p := New(cfg)
	c, cancel := context.WithCancel(ctx)
	done := make(chan struct{})
	go func() { p.Run(c); close(done) }()
	t.Cleanup(func() { cancel(); <-done })
	return p
}

type testWriter struct{ t *testing.T }

func (w testWriter) Write(b []byte) (int, error) {
	w.t.Log(strings.TrimSpace(string(b)))
	return len(b), nil
}

// backend answers every connection with its name and a newline.
type backend struct {
	name string
	ln   net.Listener
	mu   sync.Mutex
	hits int
}

func newBackend(t *testing.T, ip string, port int, name string) *backend {
	t.Helper()
	ln, err := net.Listen("tcp", net.JoinHostPort(ip, strconv.Itoa(port)))
	if err != nil {
		t.Fatal(err)
	}
	b := &backend{name: name, ln: ln}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			b.mu.Lock()
			b.hits++
			b.mu.Unlock()
			fmt.Fprintln(c, name)
			c.Close()
		}
	}()
	return b
}

// freePort finds a port free on all of 127.0.0.1-3 (the service port on
// .1, the backends on .2 and .3 share their target port).
func freePort(t *testing.T) int {
	t.Helper()
	for range 50 {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		port := ln.Addr().(*net.TCPAddr).Port
		ln.Close()
		ok := true
		for _, ip := range []string{"127.0.0.2", "127.0.0.3"} {
			l, err := net.Listen("tcp", net.JoinHostPort(ip, strconv.Itoa(port)))
			if err != nil {
				ok = false
				break
			}
			l.Close()
		}
		if ok {
			return port
		}
	}
	t.Fatal("no free port")
	return 0
}

func ask(addr string) (string, error) {
	c, err := net.DialTimeout("tcp", addr, time.Second)
	if err != nil {
		return "", err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(2 * time.Second))
	line, err := bufio.NewReader(c).ReadString('\n')
	return strings.TrimSpace(line), err
}

func eventually(t *testing.T, timeout time.Duration, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

var (
	svcRes2, _ = api.ResourceByPlural("services")
	epRes2, _  = api.ResourceByPlural("endpoints")
)

func setEndpoints(t *testing.T, admin *client.Client, svc *api.Object, addrs ...api.EndpointAddress) {
	t.Helper()
	spec := api.Encode(api.EndpointsSpec{Addresses: append([]api.EndpointAddress{}, addrs...)})
	owner := []api.OwnerReference{{Kind: "Service", Name: svc.Metadata.Name, UID: svc.Metadata.UID, Controller: true}}
	o, err := admin.Get(ctx, epRes2, "default", svc.Metadata.Name)
	if client.Code(err) == 404 {
		if _, err := admin.Create(ctx, epRes2, "default", &api.Object{Metadata: api.Meta{Name: svc.Metadata.Name, OwnerReferences: owner}, Spec: spec}); err != nil {
			t.Fatal(err)
		}
		return
	}
	if err != nil {
		t.Fatal(err)
	}
	o.Spec = spec
	o.Metadata.OwnerReferences = owner
	if _, err := admin.Update(ctx, epRes2, o); err != nil {
		t.Fatal(err)
	}
}

func TestProxyForwardsToLocalEndpointsInTurn(t *testing.T) {
	admin, url := cluster(t)
	port, target := freePort(t), freePort(t)
	a := newBackend(t, "127.0.0.2", target, "a")
	b := newBackend(t, "127.0.0.3", target, "b")
	svc, err := admin.Create(ctx, svcRes2, "default", &api.Object{Metadata: api.Meta{Name: "web"},
		Spec: api.Encode(api.ServiceSpec{Selector: map[string]string{"app": "web"}, Port: port, TargetPort: target})})
	if err != nil {
		t.Fatal(err)
	}
	setEndpoints(t, admin, svc,
		api.EndpointAddress{IP: "127.0.0.2", Port: target, Pod: "a", Node: "n1"},
		api.EndpointAddress{IP: "127.0.0.3", Port: target, Pod: "b", Node: "n1"},
		// On another node: not reachable from here (package doc), never used.
		api.EndpointAddress{IP: "127.0.0.4", Port: target, Pod: "c", Node: "n2"},
	)
	p := start(t, url)
	addr := net.JoinHostPort("127.0.0.1", strconv.Itoa(port))
	eventually(t, 5*time.Second, "the service answers", func() bool { _, err := ask(addr); return err == nil })

	seen := map[string]int{}
	for range 20 {
		name, err := ask(addr)
		if err != nil {
			t.Fatal(err)
		}
		seen[name]++
	}
	// In turn: exactly half each.
	if seen["a"] != 10 || seen["b"] != 10 || len(seen) != 2 {
		t.Fatalf("answers %v, want 10 a and 10 b", seen)
	}

	// b leaves the endpoints (it stopped being Ready): from the next round
	// on, nothing more goes to it.
	setEndpoints(t, admin, svc, api.EndpointAddress{IP: "127.0.0.2", Port: target, Pod: "a", Node: "n1"})
	removed := time.Now()
	var lastB time.Time
	for time.Since(removed) < time.Second {
		if name, err := ask(addr); err == nil && name == "b" {
			lastB = time.Now()
		}
	}
	if !lastB.IsZero() && lastB.Sub(removed) > 200*time.Millisecond {
		t.Fatalf("b still answered %v after it left the endpoints", lastB.Sub(removed))
	}
	t.Logf("last answer from b %v after the endpoints changed", lastB.Sub(removed))
	b.mu.Lock()
	hitsB := b.hits
	b.mu.Unlock()
	for range 10 {
		if name, err := ask(addr); err != nil || name != "a" {
			t.Fatalf("got %q %v, want a", name, err)
		}
	}
	b.mu.Lock()
	if b.hits != hitsB {
		t.Fatalf("b got %d more connections", b.hits-hitsB)
	}
	b.mu.Unlock()

	// An endpoint that does not answer is skipped: the connection goes to
	// the next one, not to an error.
	a.ln.Close()
	setEndpoints(t, admin, svc,
		api.EndpointAddress{IP: "127.0.0.2", Port: target, Pod: "a", Node: "n1"},
		api.EndpointAddress{IP: "127.0.0.3", Port: target, Pod: "b", Node: "n1"})
	eventually(t, 5*time.Second, "b back", func() bool { n, _ := ask(addr); return n == "b" })
	for range 6 {
		if name, err := ask(addr); err != nil || name != "b" {
			t.Fatalf("with a down: %q %v", name, err)
		}
	}

	// No endpoint at all: the connection is closed at once, not left hanging.
	setEndpoints(t, admin, svc)
	eventually(t, 5*time.Second, "no endpoints", func() bool { _, err := ask(addr); return err != nil })
	began := time.Now()
	if _, err := ask(addr); err == nil || time.Since(began) > time.Second {
		t.Fatalf("with no endpoints: %v after %v", err, time.Since(began))
	}

	// The service is deleted: nothing listens on its port any more.
	if err := admin.Delete(ctx, svcRes2, "default", "web", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 5*time.Second, "listener closed", func() bool {
		c, err := net.DialTimeout("tcp", addr, 200*time.Millisecond)
		if err == nil {
			c.Close()
		}
		return err != nil
	})
	if p.Forwarded.Load() == 0 {
		t.Fatal("nothing counted")
	}
}

// Endpoints of an older service with the same name are not used: they
// belong to another uid until the controller rewrites them.
func TestProxyIgnoresEndpointsOfAnotherService(t *testing.T) {
	admin, url := cluster(t)
	port, target := freePort(t), freePort(t)
	newBackend(t, "127.0.0.2", target, "a")
	svc, err := admin.Create(ctx, svcRes2, "default", &api.Object{Metadata: api.Meta{Name: "web"},
		Spec: api.Encode(api.ServiceSpec{Selector: map[string]string{"app": "web"}, Port: port, TargetPort: target})})
	if err != nil {
		t.Fatal(err)
	}
	stale := *svc
	stale.Metadata.UID = "00000000-0000-4000-8000-000000000000"
	setEndpoints(t, admin, &stale, api.EndpointAddress{IP: "127.0.0.2", Port: target, Pod: "a", Node: "n1"})
	start(t, url)
	addr := net.JoinHostPort("127.0.0.1", strconv.Itoa(port))
	eventually(t, 5*time.Second, "listening", func() bool {
		c, err := net.DialTimeout("tcp", addr, 200*time.Millisecond)
		if err == nil {
			c.Close()
		}
		return err == nil
	})
	time.Sleep(200 * time.Millisecond)
	if name, err := ask(addr); err == nil {
		t.Fatalf("forwarded to %q through another service's endpoints", name)
	}
	setEndpoints(t, admin, svc, api.EndpointAddress{IP: "127.0.0.2", Port: target, Pod: "a", Node: "n1"})
	eventually(t, 5*time.Second, "forwarded once owned", func() bool { n, _ := ask(addr); return n == "a" })
}

// A half-close goes through: a client that sends, then closes its write
// side, still gets the whole answer.
func TestSpliceKeepsHalfClose(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		got, _ := io.ReadAll(c) // until the client's half-close
		c.Write([]byte("echo:" + string(got)))
	}()
	front, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer front.Close()
	go func() {
		in, err := front.Accept()
		if err != nil {
			return
		}
		out, err := net.Dial("tcp", ln.Addr().String())
		if err != nil {
			in.Close()
			return
		}
		splice(in, out)
		in.Close()
	}()
	c, err := net.Dial("tcp", front.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	c.Write([]byte("hello"))
	c.(*net.TCPConn).CloseWrite()
	c.SetDeadline(time.Now().Add(2 * time.Second))
	got, err := io.ReadAll(c)
	if err != nil || string(got) != "echo:hello" {
		t.Fatalf("got %q %v", got, err)
	}
}
