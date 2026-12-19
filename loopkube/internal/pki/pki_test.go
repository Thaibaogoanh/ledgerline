package pki

import (
	"bufio"
	"crypto/x509"
	"encoding/pem"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"loopkube/internal/apiserver"
)

func readCert(t *testing.T, path string) *x509.Certificate {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	b, _ := pem.Decode(raw)
	if b == nil {
		t.Fatalf("%s: no PEM", path)
	}
	c, err := x509.ParseCertificate(b.Bytes)
	if err != nil {
		t.Fatal(err)
	}
	return c
}

func initDir(t *testing.T, nodes ...string) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "cluster")
	_, err := Init(dir, InitOptions{DNSNames: []string{"localhost", "api.local"}, IPs: []net.IP{net.ParseIP("127.0.0.1")}, Nodes: nodes})
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

// The server certificate is good for exactly its names, for serving only,
// and only under this cluster's CA.
func TestInitMakesAChainForTheServerOnly(t *testing.T) {
	dir := initDir(t, "n1")
	ca := readCert(t, filepath.Join(dir, CAFile))
	srv := readCert(t, filepath.Join(dir, ServerFile))
	if !ca.IsCA || !ca.MaxPathLenZero || ca.MaxPathLen != 0 {
		t.Fatalf("CA: IsCA %v, path length %d/%v", ca.IsCA, ca.MaxPathLen, ca.MaxPathLenZero)
	}
	if srv.IsCA || srv.KeyUsage&x509.KeyUsageCertSign != 0 {
		t.Fatal("the server certificate could sign certificates")
	}
	if srv.NotAfter.After(ca.NotAfter) {
		t.Fatal("the server certificate outlives its CA")
	}
	pool := x509.NewCertPool()
	pool.AddCert(ca)
	verify := func(name string, usage x509.ExtKeyUsage) error {
		_, err := srv.Verify(x509.VerifyOptions{Roots: pool, DNSName: name, KeyUsages: []x509.ExtKeyUsage{usage}})
		return err
	}
	for _, name := range []string{"localhost", "api.local", "127.0.0.1"} {
		if err := verify(name, x509.ExtKeyUsageServerAuth); err != nil {
			t.Errorf("%s: %v", name, err)
		}
	}
	for _, name := range []string{"evil.example", "10.0.0.1", "api.local.evil.example"} {
		if verify(name, x509.ExtKeyUsageServerAuth) == nil {
			t.Errorf("%s: the certificate passes for a name it was not made for", name)
		}
	}
	if verify("localhost", x509.ExtKeyUsageClientAuth) == nil {
		t.Error("the server certificate passes as a client certificate")
	}
	// Another cluster's CA, or the system roots, do not vouch for it.
	other := initDir(t)
	otherPool := x509.NewCertPool()
	otherPool.AddCert(readCert(t, filepath.Join(other, CAFile)))
	if _, err := srv.Verify(x509.VerifyOptions{Roots: otherPool, DNSName: "localhost"}); err == nil {
		t.Error("another cluster's CA accepts this server")
	}
	if _, err := srv.Verify(x509.VerifyOptions{DNSName: "localhost"}); err == nil {
		t.Error("the system roots accept this server")
	}
	// And the CA key read back is the CA's.
	certPEM, _ := os.ReadFile(filepath.Join(dir, CAFile))
	keyPEM, _ := os.ReadFile(filepath.Join(dir, CAKeyFile))
	if _, err := LoadCA(certPEM, keyPEM); err != nil {
		t.Fatal(err)
	}
	otherKey, _ := os.ReadFile(filepath.Join(other, CAKeyFile))
	if _, err := LoadCA(certPEM, otherKey); err == nil {
		t.Fatal("LoadCA paired a CA with another CA's key")
	}
	if _, err := LoadCA(certPEM, certPEM); err == nil {
		t.Fatal("LoadCA took a certificate for a key")
	}
	srvPEM, _ := os.ReadFile(filepath.Join(dir, ServerFile))
	srvKey, _ := os.ReadFile(filepath.Join(dir, ServerKeyFile))
	if _, err := LoadCA(srvPEM, srvKey); err == nil {
		t.Fatal("LoadCA took the server certificate for a CA")
	}
}

// One random token per identity; the API server's file holds only their
// hashes, and each maps to its own identity.
func TestInitTokens(t *testing.T) {
	dir := initDir(t, "n1", "n2")
	hashes, err := os.ReadFile(filepath.Join(dir, TokensFile))
	if err != nil {
		t.Fatal(err)
	}
	tokens, err := apiserver.LoadTokens(strings.NewReader(string(hashes)))
	if err != nil {
		t.Fatal(err)
	}
	seen := map[string]bool{}
	for _, id := range []string{"admin", "scheduler", "controller", "node:n1", "node:n2"} {
		raw, err := os.ReadFile(filepath.Join(dir, TokenFile(id)))
		if err != nil {
			t.Fatal(err)
		}
		tok := strings.TrimSpace(string(raw))
		if len(tok) != 64 || seen[tok] {
			t.Fatalf("%s: token of %d characters, repeated %v", id, len(tok), seen[tok])
		}
		seen[tok] = true
		if strings.Contains(string(hashes), tok) {
			t.Fatalf("%s: the token itself is in the tokens file", id)
		}
		if got, ok := tokens.Identify(tok); !ok || string(got) != id {
			t.Fatalf("token of %s identifies as %q %v", id, got, ok)
		}
	}
	sc := bufio.NewScanner(strings.NewReader(string(hashes)))
	n := 0
	for sc.Scan() {
		if !strings.HasPrefix(sc.Text(), "#") {
			n++
		}
	}
	if n != 5 {
		t.Fatalf("%d tokens in the file, want 5", n)
	}
}

func TestInitFileModes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("no permission bits on Windows")
	}
	dir := initDir(t, "n1")
	fi, _ := os.Stat(dir)
	if fi.Mode().Perm() != 0o700 {
		t.Errorf("directory mode %04o", fi.Mode().Perm())
	}
	want := map[string]os.FileMode{CAFile: 0o644, ServerFile: 0o644, CAKeyFile: 0o600, ServerKeyFile: 0o600, TokensFile: 0o600, TokenFile("admin"): 0o600, TokenFile("node:n1"): 0o600}
	for name, mode := range want {
		fi, err := os.Stat(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		// Secrets exactly 0600; public files at most 0644 (a umask may take
		// away more).
		if got := fi.Mode().Perm(); mode == 0o600 && got != 0o600 || got&^0o644 != 0 {
			t.Errorf("%s: mode %04o, want %04o", name, fi.Mode().Perm(), mode)
		}
	}
	if err := CheckPrivate(filepath.Join(dir, CAKeyFile)); err != nil {
		t.Fatal(err)
	}
	if err := CheckPrivate(filepath.Join(dir, CAFile)); err == nil {
		t.Fatal("CheckPrivate passed a 0644 file")
	}
}

// init never overwrites: a second run against a cluster's directory (with
// its CA key, which everything trusts) changes nothing.
func TestInitNeverOverwrites(t *testing.T) {
	dir := initDir(t)
	before, _ := os.ReadFile(filepath.Join(dir, CAKeyFile))
	if _, err := Init(dir, InitOptions{IPs: []net.IP{net.ParseIP("127.0.0.1")}}); err == nil || !strings.Contains(err.Error(), "not empty") {
		t.Fatalf("second init: %v", err)
	}
	after, _ := os.ReadFile(filepath.Join(dir, CAKeyFile))
	if string(before) != string(after) {
		t.Fatal("the CA key changed")
	}
	if err := WriteNew(filepath.Join(dir, CAKeyFile), []byte("x"), 0o600); err == nil {
		t.Fatal("WriteNew overwrote a file")
	}
	empty := t.TempDir()
	if _, err := Init(empty, InitOptions{DNSNames: []string{"localhost"}}); err != nil {
		t.Fatalf("an empty directory: %v", err)
	}
	for _, bad := range [][]string{{"a/b"}, {"x:y"}, {""}, {"n1", "n1"}} {
		// Refused up front, by name: not by a file that happens to exist.
		if _, err := Init(filepath.Join(t.TempDir(), "c"), InitOptions{DNSNames: []string{"localhost"}, Nodes: bad}); err == nil || !strings.Contains(err.Error(), "bad or repeated node name") {
			t.Errorf("nodes %q: %v", bad, err)
		}
	}
	if _, err := Init(filepath.Join(t.TempDir(), "c"), InitOptions{}); err == nil {
		t.Error("a server certificate without names")
	}
}

func TestServerCertificateEndsWithItsCA(t *testing.T) {
	now := time.Now()
	ca, err := NewCA("short", now, time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	certPEM, _, err := ca.IssueServer("s", []string{"localhost"}, nil, now, 24*time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	b, _ := pem.Decode(certPEM)
	c, _ := x509.ParseCertificate(b.Bytes)
	if !c.NotAfter.Equal(ca.Cert.NotAfter) {
		t.Fatalf("server certificate ends %v, CA %v", c.NotAfter, ca.Cert.NotAfter)
	}
}
