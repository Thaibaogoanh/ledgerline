package main

import (
	"crypto/x509"
	"encoding/binary"
	"encoding/pem"
	"io"
	"net"
	"os"
	"os/signal"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"
)

// The test binary doubles as the child: with LOOPDB_TLS_HELPER set it acts
// as a backend instead of running tests.
func TestMain(m *testing.M) {
	switch mode := os.Getenv("LOOPDB_TLS_HELPER"); {
	case mode == "":
		os.Exit(m.Run())
	case mode == "exit3":
		os.Exit(3)
	case strings.HasPrefix(mode, "backend:"):
		helperBackend(strings.TrimPrefix(mode, "backend:"))
	}
}

// helperBackend answers startups with SASL (a password is needed) after a
// short delay, as a database that takes a moment to open; on SIGTERM it
// writes a marker file and exits 0.
func helperBackend(addr string) {
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, syscall.SIGTERM)
	time.Sleep(300 * time.Millisecond)
	l, err := net.Listen("tcp", addr)
	if err != nil {
		os.Exit(9)
	}
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			var n [4]byte
			io.ReadFull(c, n[:])
			io.ReadFull(c, make([]byte, binary.BigEndian.Uint32(n[:])-4))
			c.Write(binary.BigEndian.AppendUint32([]byte{'R', 0, 0, 0, 8}, 10))
			c.Close()
		}
	}()
	<-stop
	if m := os.Getenv("LOOPDB_TLS_MARKER"); m != "" {
		os.WriteFile(m, []byte("stopped"), 0o600)
	}
	os.Exit(0)
}

func helper(t *testing.T, mode string, extra ...string) *Child {
	t.Helper()
	os.Setenv("LOOPDB_TLS_HELPER", mode)
	for i := 0; i+1 < len(extra); i += 2 {
		os.Setenv(extra[i], extra[i+1])
	}
	t.Cleanup(func() {
		os.Unsetenv("LOOPDB_TLS_HELPER")
		for i := 0; i+1 < len(extra); i += 2 {
			os.Unsetenv(extra[i])
		}
	})
	c, err := StartChild([]string{os.Args[0]})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Stop(time.Second) })
	return c
}

func freeAddr(t *testing.T) string {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer l.Close()
	return l.Addr().String()
}

// The proxy waits for a backend that is still starting, then sees it wants
// a password.
func TestWaitsForTheChildBackend(t *testing.T) {
	addr := freeAddr(t)
	c := helper(t, "backend:"+addr)
	t0 := time.Now()
	need, err := WaitBackend(addr, c, 10*time.Second)
	if err != nil || !need {
		t.Fatalf("need=%v err=%v", need, err)
	}
	if time.Since(t0) < 200*time.Millisecond {
		t.Fatal("answered before the backend listened: the probe hit something else")
	}
}

// A backend that dies while starting ends the wait at once, with its
// status, instead of after the whole limit.
func TestChildThatDiesEndsTheWait(t *testing.T) {
	c := helper(t, "exit3")
	t0 := time.Now()
	_, err := WaitBackend(freeAddr(t), c, 30*time.Second)
	if err == nil || !strings.Contains(err.Error(), "before it answered") {
		t.Fatalf("err = %v", err)
	}
	if time.Since(t0) > 5*time.Second {
		t.Fatal("waited for the limit although the child was dead")
	}
	if c.ExitCode() != 3 {
		t.Fatalf("exit code %d, want the child's 3", c.ExitCode())
	}
	// Without a child, a backend that does not answer is an error at once.
	if _, err := WaitBackend(freeAddr(t), nil, time.Minute); err == nil {
		t.Fatal("no backend, no child: no error")
	}
}

// Stop asks first (SIGTERM, so loopdb can finish its WAL), then kills.
func TestStopAsksTheChildFirst(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("no SIGTERM on Windows")
	}
	marker := filepath.Join(t.TempDir(), "stopped")
	addr := freeAddr(t)
	c := helper(t, "backend:"+addr, "LOOPDB_TLS_MARKER", marker)
	if _, err := WaitBackend(addr, c, 10*time.Second); err != nil {
		t.Fatal(err)
	}
	c.Stop(5 * time.Second)
	if b, err := os.ReadFile(marker); err != nil || string(b) != "stopped" {
		t.Fatalf("the child did not get SIGTERM: %v", err)
	}
	if c.ExitCode() != 1 {
		t.Fatalf("a backend that stops with 0 still counts as a failure: %d", c.ExitCode())
	}
}

func itoa(n int) string { return strconv.Itoa(n) }

func atoi(s string) int { n, _ := strconv.Atoi(s); return n }

// writeCert puts a throwaway certificate and key in files, as loopdb-tls
// takes them.
func writeCert(t *testing.T) (string, string) {
	t.Helper()
	cert, _ := testCert(t)
	der, err := x509.MarshalPKCS8PrivateKey(cert.PrivateKey)
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	c, k := filepath.Join(dir, "c.pem"), filepath.Join(dir, "k.pem")
	os.WriteFile(c, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert.Certificate[0]}), 0o600)
	os.WriteFile(k, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}), 0o600)
	return c, k
}
