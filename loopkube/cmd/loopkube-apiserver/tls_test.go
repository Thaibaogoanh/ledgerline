package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"loopkube/internal/api"
	"loopkube/internal/client"
	"loopkube/internal/pki"
	"loopkube/internal/testdb"
)

// newCluster runs `init` and checks it printed file names, not secrets.
func newCluster(t *testing.T, bin string, args ...string) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "cluster")
	out, err := exec.Command(bin, append([]string{"init", "--dir", dir}, args...)...).CombinedOutput()
	if err != nil {
		t.Fatalf("init: %v %s", err, out)
	}
	files, _ := os.ReadDir(dir)
	for _, f := range files {
		if !strings.HasPrefix(f.Name(), "token-") && !strings.HasSuffix(f.Name(), "-key.pem") {
			continue
		}
		raw, _ := os.ReadFile(filepath.Join(dir, f.Name()))
		secret := strings.TrimSpace(string(raw))
		if strings.Contains(string(out), secret) || strings.Contains(string(out), pki.HashToken(secret)) {
			t.Fatalf("init printed the content of %s", f.Name())
		}
	}
	if !strings.Contains(string(out), pki.TokenFile("node:node-1")) {
		t.Fatalf("init output: %s", out)
	}
	return dir
}

// The B6 evidence, over a real TLS connection to the real binary: no
// token, 401; a node's token on the scheduler's bind, 403; the right
// token, through. And no way to talk to it without TLS.
func TestServeOverTLS(t *testing.T) {
	bin := build(t)
	dir := newCluster(t, bin, "--san", "127.0.0.1", "--san", "localhost", "--node", "node-1")
	db := testdb.Start(t, admin, kube)
	migrateDB(t, bin, db)
	_, url := run(t, bin, kube.Password, "serve", "--listen", "127.0.0.1:0", "--db", db.Addr, "--db-user", kube.Name, "--db-password-file", "-",
		"--tls-cert", filepath.Join(dir, pki.ServerFile), "--tls-key", filepath.Join(dir, pki.ServerKeyFile),
		"--tokens-file", filepath.Join(dir, pki.TokensFile))
	if url == "" {
		t.Fatal("serve did not start")
	}
	addr := strings.TrimPrefix(url, "http://")
	url = "https://" + addr
	ca := filepath.Join(dir, pki.CAFile)
	as := func(id string) *client.Client {
		c, err := client.Load(url, filepath.Join(dir, pki.TokenFile(id)), ca)
		if err != nil {
			t.Fatal(err)
		}
		return c
	}
	ctx := context.Background()
	pods, _ := api.ResourceByPlural("pods")

	// Plain HTTP to the TLS port: refused, nothing served.
	if resp, err := http.Get("http://" + addr + "/api/v1/nodes"); err == nil {
		resp.Body.Close()
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("plain http: %d", resp.StatusCode)
		}
	}

	// TLS 1.2 and older: no handshake (TLS 1.3 only).
	caPEM, _ := os.ReadFile(ca)
	pool := x509.NewCertPool()
	pool.AppendCertsFromPEM(caPEM)
	if conn, err := tls.Dial("tcp", addr, &tls.Config{RootCAs: pool, MaxVersion: tls.VersionTLS12}); err == nil {
		conn.Close()
		t.Fatal("a TLS 1.2 handshake succeeded")
	}
	if conn, err := tls.Dial("tcp", addr, &tls.Config{RootCAs: pool}); err != nil {
		t.Fatalf("TLS 1.3: %v", err)
	} else {
		conn.Close()
	}

	// TLS, but no token: 401.
	anon := as("admin")
	anon.Token = ""
	if _, err := anon.List(ctx, pods, "default"); client.Code(err) != 401 {
		t.Fatalf("no token: %v", err)
	}
	// Malformed Authorization headers: never anyone, least of all admin.
	https := &http.Client{Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: pool}}}
	adminTok, _ := os.ReadFile(filepath.Join(dir, pki.TokenFile("admin")))
	for _, h := range []string{"Bearer ", "Bearer", "Bearer  " + strings.TrimSpace(string(adminTok)), "Basic " + strings.TrimSpace(string(adminTok)), strings.TrimSpace(string(adminTok))} {
		req, _ := http.NewRequest("GET", url+"/api/v1/namespaces/default/pods", nil)
		req.Header.Set("Authorization", h)
		resp, err := https.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		if resp.StatusCode != 401 {
			t.Fatalf("Authorization %.9q...: %d", h, resp.StatusCode)
		}
	}
	wrong := as("admin")
	wrong.Token = strings.Repeat("0", 64)
	if _, err := wrong.List(ctx, pods, "default"); client.Code(err) != 401 {
		t.Fatalf("unknown token: %v", err)
	}

	adminC := as("admin")
	pod := &api.Object{Kind: "Pod", Metadata: api.Meta{Name: "web"}, Spec: json.RawMessage(`{"image":"i"}`)}
	if _, err := adminC.Create(ctx, pods, "default", pod); err != nil {
		t.Fatalf("admin create: %v", err)
	}
	// A node's token calling the scheduler's API: 403.
	if _, err := as("node:node-1").Bind(ctx, "default", "web", "node-1"); client.Code(err) != 403 {
		t.Fatalf("node binds: %v", err)
	}
	// The controller may not either, nor may the scheduler create pods.
	if _, err := as("controller").Bind(ctx, "default", "web", "node-1"); client.Code(err) != 403 {
		t.Fatalf("controller binds: %v", err)
	}
	if _, err := as("scheduler").Create(ctx, pods, "default", &api.Object{Kind: "Pod", Metadata: api.Meta{Name: "x"}, Spec: json.RawMessage(`{"image":"i"}`)}); client.Code(err) != 403 {
		t.Fatalf("scheduler creates: %v", err)
	}
	// The scheduler's own token gets past the rights check: what stops it
	// now is that node-1 does not exist (422), not who it is.
	if _, err := as("scheduler").Bind(ctx, "default", "web", "node-1"); client.Code(err) == 403 || client.Code(err) == 401 {
		t.Fatalf("scheduler binds: %v", err)
	}
}

// serve does not start in a way that would give tokens away.
func TestServeRefusesUnsafeListening(t *testing.T) {
	bin := build(t)
	dir := newCluster(t, bin, "--san", "127.0.0.1", "--node", "node-1")
	base := []string{"serve", "--db", "127.0.0.1:1", "--db-user", "kube", "--db-password-file", "-", "--tokens-file", filepath.Join(dir, pki.TokensFile)}
	cert, key := filepath.Join(dir, pki.ServerFile), filepath.Join(dir, pki.ServerKeyFile)
	cases := []struct {
		args []string
		want string
	}{
		{nil, "--tls-cert and --tls-key are required"},
		{[]string{"--tls-cert", cert}, "--tls-cert and --tls-key are required"},
		{[]string{"--insecure-http", "--listen", "0.0.0.0:6443"}, "only on a loopback address"},
		{[]string{"--insecure-http", "--listen", "10.0.0.5:6443"}, "only on a loopback address"},
		{[]string{"--insecure-http", "--tls-cert", cert, "--tls-key", key}, "exclude each other"},
		// Swapped: refused either way (on Linux, first because the "key",
		// being a certificate, is 0644).
		{[]string{"--tls-cert", key, "--tls-key", cert}, "--tls-key"},
	}
	if runtime.GOOS != "windows" {
		open := filepath.Join(t.TempDir(), "key.pem")
		raw, _ := os.ReadFile(key)
		os.WriteFile(open, raw, 0o644)
		cases = append(cases, struct {
			args []string
			want string
		}{[]string{"--tls-cert", cert, "--tls-key", open}, "readable by others"})
	}
	for _, c := range cases {
		cmd := exec.Command(bin, append(append([]string{}, base...), c.args...)...)
		cmd.Stdin = strings.NewReader("pw\n")
		out, err := cmd.CombinedOutput()
		if err == nil || !strings.Contains(string(out), c.want) {
			t.Errorf("%v: %v %s, want %q", c.args, err, out, c.want)
		}
	}
	// init: names required, an existing cluster never overwritten.
	if out, err := exec.Command(bin, "init", "--dir", filepath.Join(t.TempDir(), "c")).CombinedOutput(); err == nil || !strings.Contains(string(out), "--san is required") {
		t.Errorf("init without --san: %v %s", err, out)
	}
	if out, err := exec.Command(bin, "init", "--dir", dir, "--san", "127.0.0.1").CombinedOutput(); err == nil || !strings.Contains(string(out), "not empty") {
		t.Errorf("init over a cluster: %v %s", err, out)
	}
	if out, err := exec.Command(bin, "init", "--dir", filepath.Join(t.TempDir(), "c"), "--san", "bad_name!").CombinedOutput(); err == nil || !strings.Contains(string(out), "neither") {
		t.Errorf("init with a bad --san: %v %s", err, out)
	}
}
