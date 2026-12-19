package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"net"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"loopkube/internal/apiserver"
	"loopkube/internal/pg"
	"loopkube/internal/pki"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

// env is a cluster made the way an operator makes one: init, then an API
// server over TLS with init's certificate and tokens.
type env struct {
	t   *testing.T
	dir string
	url string
}

func newEnv(t *testing.T) *env {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "cluster")
	if _, err := pki.Init(dir, pki.InitOptions{IPs: []net.IP{net.ParseIP("127.0.0.1")}, Nodes: []string{"node-1"}}); err != nil {
		t.Fatal(err)
	}
	dbAdmin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	dbKube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, dbAdmin, dbKube)
	if err := store.Migrate(context.Background(), pg.Config{Addr: db.Addr, User: dbAdmin.Name, Password: dbAdmin.Password}, dbKube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: dbKube.Name, Password: dbKube.Password}})
	t.Cleanup(st.Close)
	f, err := os.Open(filepath.Join(dir, pki.TokensFile))
	if err != nil {
		t.Fatal(err)
	}
	tokens, err := apiserver.LoadTokens(f)
	f.Close()
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	cert, err := tls.LoadX509KeyPair(filepath.Join(dir, pki.ServerFile), filepath.Join(dir, pki.ServerKeyFile))
	if err != nil {
		t.Fatal(err)
	}
	ts := httptest.NewUnstartedServer(srv)
	ts.TLS = &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13}
	ts.StartTLS()
	t.Cleanup(ts.Close)
	return &env{t: t, dir: dir, url: ts.URL}
}

// ctl runs loopctl as identity id and returns its exit code, stdout and
// stderr.
func (e *env) ctl(id, stdin string, args ...string) (int, string, string) {
	e.t.Helper()
	var out, errw bytes.Buffer
	full := append([]string{"--api", e.url, "--ca", filepath.Join(e.dir, pki.CAFile), "--token-file", filepath.Join(e.dir, pki.TokenFile(id))}, args...)
	code := run(full, strings.NewReader(stdin), &out, &errw)
	return code, out.String(), errw.String()
}

func (e *env) must(id, stdin string, args ...string) string {
	e.t.Helper()
	code, out, errs := e.ctl(id, stdin, args...)
	if code != 0 {
		e.t.Fatalf("loopctl %v: exit %d\n%s%s", args, code, out, errs)
	}
	return out
}

const manifest = `
{"kind": "Secret", "metadata": {"name": "db-pass"}, "data": {"password": "hunter2-very-secret"}}
[
  {"apiVersion": "loopkube/v1", "kind": "Service", "metadata": {"name": "web"},
   "spec": {"selector": {"app": "web"}, "port": 8080}},
  {"kind": "ReplicaSet", "metadata": {"name": "web", "namespace": "default"},
   "spec": {"replicas": 2, "selector": {"app": "web"},
            "template": {"labels": {"app": "web"}, "spec": {"image": "web:1"}}}}
]
`

func TestApplyGetDelete(t *testing.T) {
	e := newEnv(t)
	out := e.must("admin", manifest, "apply", "-f", "-")
	for _, want := range []string{"secret/db-pass created", "service/web created", "replicaset/web created"} {
		if !strings.Contains(out, want) {
			t.Fatalf("apply: %q lacks %q", out, want)
		}
	}
	// Again: nothing to do.
	out = e.must("admin", manifest, "apply", "-f", "-")
	if strings.Count(out, "unchanged") != 3 {
		t.Fatalf("second apply: %q", out)
	}
	// A change to one object changes that one only.
	changed := strings.Replace(manifest, `"port": 8080`, `"port": 8081`, 1)
	out = e.must("admin", changed, "apply", "-f", "-")
	if !strings.Contains(out, "service/web configured") || strings.Count(out, "unchanged") != 2 {
		t.Fatalf("apply after a change: %q", out)
	}

	// A file works as well as stdin, and so do short names.
	file := filepath.Join(t.TempDir(), "m.json")
	os.WriteFile(file, []byte(changed), 0o644)
	if out := e.must("admin", "", "apply", "-f", file); strings.Count(out, "unchanged") != 3 {
		t.Fatalf("apply -f file: %q", out)
	}
	out = e.must("admin", "", "get", "svc")
	if !strings.Contains(out, "web") || !strings.Contains(out, "8081->8081") || !strings.Contains(out, "app=web") {
		t.Fatalf("get svc: %q", out)
	}
	out = e.must("admin", "", "get", "rs", "web")
	if !strings.Contains(out, "0/2") {
		t.Fatalf("get rs web: %q", out)
	}

	// A secret's value does not reach the terminal unless asked for.
	out = e.must("admin", "", "get", "secrets")
	if strings.Contains(out, "hunter2") || !strings.Contains(out, "db-pass") {
		t.Fatalf("get secrets: %q", out)
	}
	out = e.must("admin", "", "get", "secret", "db-pass", "-o", "json")
	if strings.Contains(out, "hunter2") || !strings.Contains(out, "19 bytes") {
		t.Fatalf("get secret -o json: %q", out)
	}
	out = e.must("admin", "", "get", "secret", "db-pass", "-o", "json", "--reveal")
	if !strings.Contains(out, "hunter2-very-secret") {
		t.Fatalf("--reveal: %q", out)
	}

	// A new secret value is a change, even with spec, labels alike.
	rotated := strings.Replace(changed, "hunter2-very-secret", "correct-horse-battery", 1)
	out = e.must("admin", rotated, "apply", "-f", "-")
	if !strings.Contains(out, "secret/db-pass configured") || strings.Count(out, "unchanged") != 2 {
		t.Fatalf("apply after a new secret value: %q", out)
	}
	if out := e.must("admin", "", "get", "secret", "db-pass", "-o", "json", "--reveal"); !strings.Contains(out, "correct-horse-battery") {
		t.Fatalf("the new value: %q", out)
	}

	// Other namespaces: -n, -A.
	e.must("admin", `{"kind":"Service","metadata":{"name":"api"},"spec":{"selector":{"app":"api"},"port":9090}}`, "apply", "-f", "-", "-n", "other")
	if out := e.must("admin", "", "get", "services"); strings.Contains(out, "api") {
		t.Fatalf("default namespace shows another's: %q", out)
	}
	if out := e.must("admin", "", "get", "services", "-n", "other"); !strings.Contains(out, "api") {
		t.Fatalf("-n other: %q", out)
	}
	if out := e.must("admin", "", "get", "services", "-A"); !strings.Contains(out, "NAMESPACE") || !strings.Contains(out, "other") || !strings.Contains(out, "default") {
		t.Fatalf("-A: %q", out)
	}

	out = e.must("admin", manifest, "delete", "-f", "-")
	if strings.Count(out, "deleted") != 3 {
		t.Fatalf("delete -f: %q", out)
	}
	e.must("admin", "", "delete", "service", "api", "-n", "other")
	if code, _, errs := e.ctl("admin", "", "get", "service", "api", "-n", "other"); code != 1 || !strings.Contains(errs, "404") {
		t.Fatalf("get after delete: %d %q", code, errs)
	}
}

// loopctl is only as strong as its token: a node's token cannot create
// workloads, and the error says why.
func TestRightsAndMistakes(t *testing.T) {
	e := newEnv(t)
	code, _, errs := e.ctl("node:node-1", manifest, "apply", "-f", "-")
	if code != 1 || strings.Count(errs, "403") != 3 {
		t.Fatalf("a node applies: %d %q", code, errs)
	}
	if code, _, errs := e.ctl("scheduler", "", "get", "secrets"); code != 1 || !strings.Contains(errs, "403") {
		t.Fatalf("the scheduler lists secrets: %d %q", code, errs)
	}
	// One bad object does not stop the rest, but the exit code says so.
	code, out, errs := e.ctl("admin", `{"kind":"Service","metadata":{"name":"ok"},"spec":{"selector":{"a":"b"},"port":1}}
{"kind":"Service","metadata":{"name":"bad"},"spec":{"port":2}}`, "apply", "-f", "-")
	if code != 1 || !strings.Contains(out, "service/ok created") || !strings.Contains(errs, "service/bad") {
		t.Fatalf("a bad object among good: %d %q %q", code, out, errs)
	}
	for _, c := range []struct{ doc, want string }{
		{`{"kind":"Service","metdata":{"name":"x"}}`, "unknown field"},
		{`{"kind":"Gadget","metadata":{"name":"x"}}`, "unknown kind"},
		{`{"kind":"Service"}`, "metadata.name are required"},
		{`{"apiVersion":"v1","kind":"Service","metadata":{"name":"x"}}`, "apiVersion"},
		{`{"kind":"Node","metadata":{"name":"x","namespace":"default"}}`, "not namespaced"},
		{`{"kind":"Service","metadata":{"name":"x","namespace":"a"}}`, "-n"},
		{`{"kind":`, "document 1"},
		{``, "no objects"},
	} {
		code, _, errs := e.ctl("admin", c.doc, "apply", "-f", "-", "-n", "b")
		if code == 0 || !strings.Contains(errs, c.want) {
			t.Errorf("%s: %d %q, want %q", c.doc, code, errs, c.want)
		}
	}
	if code, _, errs := e.ctl("admin", "", "get", "gadgets"); code != 2 || !strings.Contains(errs, "unknown resource") {
		t.Fatalf("get gadgets: %d %q", code, errs)
	}
	if code, _, errs := e.ctl("admin", "", "frobnicate"); code != 2 || !strings.Contains(errs, "unknown command") {
		t.Fatalf("unknown command: %d %q", code, errs)
	}
	// Without the CA there is no talking to the server at all.
	var o, ew bytes.Buffer
	if code := run([]string{"--api", e.url, "--token-file", filepath.Join(e.dir, pki.TokenFile("admin")), "get", "pods"}, nil, &o, &ew); code != 2 || !strings.Contains(ew.String(), "--ca is required") {
		t.Fatalf("no --ca: %d %q", code, ew.String())
	}
	// Another cluster's CA: the handshake fails before the token is sent.
	other := filepath.Join(t.TempDir(), "other")
	pki.Init(other, pki.InitOptions{IPs: []net.IP{net.ParseIP("127.0.0.1")}})
	ew.Reset()
	if code := run([]string{"--api", e.url, "--ca", filepath.Join(other, pki.CAFile), "--token-file", filepath.Join(e.dir, pki.TokenFile("admin")), "get", "pods"}, nil, &o, &ew); code != 1 || !strings.Contains(ew.String(), "certificate") {
		t.Fatalf("another cluster's CA: %d %q", code, ew.String())
	}
}
