// Package testdb starts a real loopdb-server (and optionally loopdb-tls in
// front of it) for tests. It is imported only from _test files.
//
// The server binary comes from $LOOPDB_SERVER, else from the loopdb build
// in this repository. Without one, tests skip, unless LOOPKUBE_REQUIRE_DB
// is set (as in CI), where they fail.
package testdb

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"fmt"
	"math/big"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

// User is an account in the auth file.
type User struct {
	Name      string
	Password  string
	Superuser bool
}

type DB struct {
	Addr string // plain loopdb-server
	// TLSAddr and TLS are set by StartTLS.
	TLSAddr string
	TLS     *tls.Config
	dir     string
	server  *exec.Cmd
	proxy   *exec.Cmd
	t       testing.TB
	users   []User
}

func repoRoot() string {
	_, file, _, _ := runtime.Caller(0)
	// .../loopkube/internal/testdb/testdb.go → repository root
	return filepath.Join(filepath.Dir(file), "..", "..", "..")
}

func exe(name string) string {
	if runtime.GOOS == "windows" {
		return name + ".exe"
	}
	return name
}

func binary(t testing.TB, env, name string) string {
	if p := os.Getenv(env); p != "" {
		return p
	}
	for _, profile := range []string{"release", "debug"} {
		p := filepath.Join(repoRoot(), "loopdb", "target", profile, exe(name))
		if _, err := os.Stat(p); err == nil {
			return p
		}
	}
	if os.Getenv("LOOPKUBE_REQUIRE_DB") != "" {
		t.Fatalf("%s not found: build loopdb (cargo build --release) or set %s", name, env)
	}
	t.Skipf("%s not built; skipping (set LOOPKUBE_REQUIRE_DB to fail instead)", name)
	return ""
}

// FreeAddr returns a loopback address with a port nothing listens on now.
func FreeAddr(t testing.TB) string {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := l.Addr().String()
	l.Close()
	return addr
}

// Start runs loopdb-server with these users (none: trust mode).
func Start(t testing.TB, users ...User) *DB {
	t.Helper()
	server := binary(t, "LOOPDB_SERVER", "loopdb-server")
	db := &DB{dir: t.TempDir(), t: t, users: users}
	args := []string{"--data", filepath.Join(db.dir, "data.db")}
	if len(users) > 0 {
		passwd := filepath.Join(filepath.Dir(server), exe("loopdb-passwd"))
		if p := os.Getenv("LOOPDB_PASSWD"); p != "" {
			passwd = p
		}
		authFile := filepath.Join(db.dir, "users.auth")
		for _, u := range users {
			flag := "--no-superuser"
			if u.Superuser {
				flag = "--superuser"
			}
			cmd := exec.Command(passwd, authFile, u.Name, flag)
			cmd.Stdin = strings.NewReader(u.Password + "\n")
			if out, err := cmd.CombinedOutput(); err != nil {
				t.Fatalf("loopdb-passwd %s: %v\n%s", u.Name, err, out)
			}
		}
		args = append(args, "--auth-file", authFile)
	}
	db.Addr = FreeAddr(t)
	db.server = exec.Command(server, append(args, "--listen", db.Addr)...)
	db.server.Stdout = os.Stderr
	db.server.Stderr = os.Stderr
	if err := db.server.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(db.Stop)
	waitListening(t, db.Addr)
	return db
}

// Stop kills the server (as a crash would) and waits for it.
func (db *DB) Stop() {
	for _, c := range []*exec.Cmd{db.proxy, db.server} {
		if c != nil && c.Process != nil && c.ProcessState == nil {
			c.Process.Kill()
			c.Wait()
		}
	}
}

// Restart starts the server again on the same data and address.
func (db *DB) Restart() {
	db.t.Helper()
	args := db.server.Args[1:]
	db.server = exec.Command(db.server.Path, args...)
	db.server.Stdout = os.Stderr
	db.server.Stderr = os.Stderr
	if err := db.server.Start(); err != nil {
		db.t.Fatal(err)
	}
	waitListening(db.t, db.Addr)
}

// StartTLS puts loopdb-tls in front, with a fresh CA. db.TLS trusts it.
func (db *DB) StartTLS() {
	t := db.t
	t.Helper()
	proxy := os.Getenv("LOOPDB_TLS")
	if proxy == "" {
		proxy = filepath.Join(db.dir, exe("loopdb-tls"))
		build := exec.Command("go", "build", "-o", proxy, ".")
		build.Dir = filepath.Join(repoRoot(), "loopdb", "tls-proxy")
		if out, err := build.CombinedOutput(); err != nil {
			t.Fatalf("build loopdb-tls: %v\n%s", err, out)
		}
	}
	certFile, keyFile, pool := makeCert(t, db.dir)
	db.TLSAddr = FreeAddr(t)
	db.proxy = exec.Command(proxy, "--listen", db.TLSAddr, "--backend", db.Addr,
		"--cert", certFile, "--key", keyFile)
	db.proxy.Stdout = os.Stderr
	db.proxy.Stderr = os.Stderr
	if err := db.proxy.Start(); err != nil {
		t.Fatal(err)
	}
	waitListening(t, db.TLSAddr)
	db.TLS = &tls.Config{RootCAs: pool, ServerName: "localhost", MinVersion: tls.VersionTLS13}
}

func waitListening(t testing.TB, addr string) {
	deadline := time.Now().Add(20 * time.Second)
	for {
		c, err := net.DialTimeout("tcp", addr, time.Second)
		if err == nil {
			c.Close()
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("nothing listens on %s: %v", addr, err)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// makeCert writes a CA-signed certificate for localhost/127.0.0.1.
func makeCert(t testing.TB, dir string) (certFile, keyFile string, pool *x509.CertPool) {
	caKey, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	ca := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "loopkube test CA"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, ca, ca, &caKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	caCert, _ := x509.ParseCertificate(caDER)
	key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	leaf := &x509.Certificate{
		SerialNumber: big.NewInt(2),
		Subject:      pkix.Name{CommonName: "localhost"},
		DNSNames:     []string{"localhost"},
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	der, err := x509.CreateCertificate(rand.Reader, leaf, caCert, &key.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	keyDER, _ := x509.MarshalECPrivateKey(key)
	certFile = filepath.Join(dir, "server.crt")
	keyFile = filepath.Join(dir, "server.key")
	write := func(path, kind string, b []byte) {
		if err := os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: b}), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write(certFile, "CERTIFICATE", der)
	write(keyFile, "EC PRIVATE KEY", keyDER)
	pool = x509.NewCertPool()
	pool.AddCert(caCert)
	return certFile, keyFile, pool
}

// Must is for test setup statements.
func Must[T any](v T, err error) T {
	if err != nil {
		panic(fmt.Sprintf("setup: %v", err))
	}
	return v
}
