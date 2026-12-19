package client

import (
	"context"
	"crypto/tls"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"

	"loopkube/internal/api"
	"loopkube/internal/pki"
)

func token(t *testing.T, value string) string {
	t.Helper()
	p := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(p, []byte(value), 0o600); err != nil {
		t.Fatal(err)
	}
	return p
}

func TestLoadRefusesUnsafeSetups(t *testing.T) {
	tok := token(t, "t\n")
	ca := filepath.Join(t.TempDir(), "ca.pem")
	os.WriteFile(ca, []byte("not a certificate"), 0o644)
	cases := []struct{ api, token, ca, want string }{
		{"http://10.0.0.5:6443", tok, "", "plain http"},
		{"http://api.example:6443", tok, "", "plain http"},
		{"https://127.0.0.1:6443", tok, "", "--ca is required"},
		{"https://127.0.0.1:6443", tok, ca, "no PEM"},
		{"ftp://127.0.0.1:6443", tok, "", "scheme"},
		{"127.0.0.1:6443", tok, "", "not a URL"},
		{"http://127.0.0.1:6443", "", "", "--token-file is required"},
		{"http://127.0.0.1:6443", token(t, " \n"), "", "empty"},
	}
	for _, c := range cases {
		if _, err := Load(c.api, c.token, c.ca); err == nil || !strings.Contains(err.Error(), c.want) {
			t.Errorf("Load(%s): %v, want %q", c.api, err, c.want)
		}
	}
	for _, ok := range []string{"http://127.0.0.1:6443", "http://localhost:6443", "http://[::1]:6443"} {
		if _, err := Load(ok, tok, ""); err != nil {
			t.Errorf("%s: %v", ok, err)
		}
	}
	if runtime.GOOS != "windows" {
		open := filepath.Join(t.TempDir(), "token")
		os.WriteFile(open, []byte("t\n"), 0o644)
		if _, err := Load("http://127.0.0.1:6443", open, ""); err == nil || !strings.Contains(err.Error(), "readable by others") {
			t.Errorf("a token anyone can read: %v", err)
		}
	}
}

// tlsServer serves with a certificate from a fresh cluster directory and
// counts the requests that got through the handshake.
func tlsServer(t *testing.T, sans ...string) (dir string, url string, seen *atomic.Int64) {
	t.Helper()
	dir = filepath.Join(t.TempDir(), "cluster")
	o := pki.InitOptions{}
	for _, s := range sans {
		if ip := net.ParseIP(s); ip != nil {
			o.IPs = append(o.IPs, ip)
		} else {
			o.DNSNames = append(o.DNSNames, s)
		}
	}
	if _, err := pki.Init(dir, o); err != nil {
		t.Fatal(err)
	}
	cert, err := tls.LoadX509KeyPair(filepath.Join(dir, pki.ServerFile), filepath.Join(dir, pki.ServerKeyFile))
	if err != nil {
		t.Fatal(err)
	}
	seen = new(atomic.Int64)
	ts := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen.Add(1)
		if r.Header.Get("Authorization") != "Bearer good" {
			w.WriteHeader(401)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Write([]byte(`{"resourceVersion":"1","items":[]}`))
	}))
	ts.TLS = &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13}
	ts.StartTLS()
	t.Cleanup(ts.Close)
	return dir, ts.URL, seen
}

// The token reaches the API server only after the server proved it holds
// a certificate from this cluster's CA for the name dialled.
func TestLoadTrustsTheClusterCAOnly(t *testing.T) {
	dir, url, seen := tlsServer(t, "127.0.0.1")
	nodes, _ := api.ResourceByPlural("nodes")
	tok := token(t, "good\n")

	c, err := Load(url, tok, filepath.Join(dir, pki.CAFile))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.List(context.Background(), nodes, ""); err != nil {
		t.Fatalf("with the cluster's CA: %v", err)
	}
	if seen.Load() != 1 {
		t.Fatalf("%d requests", seen.Load())
	}

	// Another cluster's CA: the handshake fails, no request is sent.
	other, _, _ := tlsServer(t, "127.0.0.1")
	c, err = Load(url, tok, filepath.Join(other, pki.CAFile))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.List(context.Background(), nodes, ""); err == nil || !strings.Contains(err.Error(), "certificate") {
		t.Fatalf("with another cluster's CA: %v", err)
	}
	if seen.Load() != 1 {
		t.Fatal("the token was sent to a server this CA does not vouch for")
	}

	// The right CA, a name the certificate is not for.
	dir2, url2, seen2 := tlsServer(t, "localhost")
	c, err = Load(url2, tok, filepath.Join(dir2, pki.CAFile)) // url2 dials 127.0.0.1
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.List(context.Background(), nodes, ""); err == nil || !strings.Contains(err.Error(), "127.0.0.1") {
		t.Fatalf("a certificate for localhost used at 127.0.0.1: %v", err)
	}
	if seen2.Load() != 0 {
		t.Fatal("a request went through")
	}
}
