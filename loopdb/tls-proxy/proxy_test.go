package main

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/binary"
	"io"
	"log"
	"math/big"
	"net"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// A throwaway CA-less certificate, made per test run: no key in the repo.
func testCert(t *testing.T) (tls.Certificate, *x509.CertPool) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	tmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "localhost"},
		DNSNames:              []string{"localhost"},
		IPAddresses:           []net.IP{net.IPv4(127, 0, 0, 1)},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(time.Hour),
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageCertSign,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
		IsCA:                  true,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}
	leaf, _ := x509.ParseCertificate(der)
	pool := x509.NewCertPool()
	pool.AddCert(leaf)
	return tls.Certificate{Certificate: [][]byte{der}, PrivateKey: key, Leaf: leaf}, pool
}

// backend stands in for loopdb-server: it echoes, and records what it got.
type backend struct {
	l        net.Listener
	accepted atomic.Int32
	mu       sync.Mutex
	got      []byte
}

func newBackend(t *testing.T) *backend {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	b := &backend{l: l}
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			b.accepted.Add(1)
			go func() {
				defer c.Close()
				buf := make([]byte, 4096)
				for {
					n, err := c.Read(buf)
					if n > 0 {
						b.mu.Lock()
						b.got = append(b.got, buf[:n]...)
						b.mu.Unlock()
						c.Write(buf[:n])
					}
					if err != nil {
						return
					}
				}
			}()
		}
	}()
	t.Cleanup(func() { l.Close() })
	return b
}

func (b *backend) received() []byte {
	b.mu.Lock()
	defer b.mu.Unlock()
	return append([]byte(nil), b.got...)
}

type env struct {
	addr string
	pool *x509.CertPool
	be   *backend
}

func start(t *testing.T, tweak func(*Proxy)) env {
	t.Helper()
	cert, pool := testCert(t)
	be := newBackend(t)
	p := &Proxy{
		Backend:          be.l.Addr().String(),
		TLS:              Config(cert),
		HandshakeTimeout: 5 * time.Second,
		MaxConns:         16,
		Log:              log.New(io.Discard, "", 0),
	}
	if tweak != nil {
		tweak(p)
	}
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go p.Serve(l)
	t.Cleanup(func() { l.Close() })
	return env{addr: l.Addr().String(), pool: pool, be: be}
}

func request(code uint32) []byte {
	m := binary.BigEndian.AppendUint32(nil, 8)
	return binary.BigEndian.AppendUint32(m, code)
}

func dial(t *testing.T, e env) net.Conn {
	c, err := net.Dial("tcp", e.addr)
	if err != nil {
		t.Fatal(err)
	}
	c.SetDeadline(time.Now().Add(10 * time.Second))
	t.Cleanup(func() { c.Close() })
	return c
}

func readByte(t *testing.T, c net.Conn) byte {
	var b [1]byte
	if _, err := io.ReadFull(c, b[:]); err != nil {
		t.Fatalf("read: %v", err)
	}
	return b[0]
}

func clientTLS(e env, alpn ...string) *tls.Config {
	return &tls.Config{RootCAs: e.pool, ServerName: "localhost", NextProtos: alpn}
}

func roundTrip(t *testing.T, c net.Conn, msg string) {
	t.Helper()
	if _, err := c.Write([]byte(msg)); err != nil {
		t.Fatal(err)
	}
	got := make([]byte, len(msg))
	if _, err := io.ReadFull(c, got); err != nil {
		t.Fatalf("relay: %v", err)
	}
	if string(got) != msg {
		t.Fatalf("relayed %q, want %q", got, msg)
	}
}

// sqlstate reads one ErrorResponse and returns its C field.
func sqlstate(t *testing.T, c net.Conn) string {
	t.Helper()
	var head [5]byte
	if _, err := io.ReadFull(c, head[:]); err != nil {
		t.Fatalf("no ErrorResponse: %v", err)
	}
	if head[0] != 'E' {
		t.Fatalf("got %q, want ErrorResponse", head[0])
	}
	body := make([]byte, binary.BigEndian.Uint32(head[1:])-4)
	io.ReadFull(c, body)
	for _, f := range bytes.Split(body, []byte{0}) {
		if len(f) > 0 && f[0] == 'C' {
			return string(f[1:])
		}
	}
	return ""
}

func noBackendConnection(t *testing.T, e env) {
	t.Helper()
	time.Sleep(100 * time.Millisecond)
	if n := e.be.accepted.Load(); n != 0 {
		t.Fatalf("%d connection(s) reached the backend", n)
	}
}

func TestSSLRequestThenTLS(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	c.Write(request(sslRequest))
	if b := readByte(t, c); b != 'S' {
		t.Fatalf("answer %q, want 'S'", b)
	}
	tc := tls.Client(c, clientTLS(e))
	if err := tc.Handshake(); err != nil {
		t.Fatal(err)
	}
	roundTrip(t, tc, "startup and everything after it")
	if v := tc.ConnectionState().Version; v != tls.VersionTLS13 {
		t.Fatalf("negotiated %x, want TLS 1.3", v)
	}
}

func TestOldTLSVersionsAreRefused(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	c.Write(request(sslRequest))
	readByte(t, c)
	cfg := clientTLS(e)
	cfg.MaxVersion = tls.VersionTLS11
	if err := tls.Client(c, cfg).Handshake(); err == nil {
		t.Fatal("TLS 1.1 accepted")
	}
	noBackendConnection(t, e)
}

func TestPlaintextStartupIsRefusedBeforeAnyPassword(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	body := binary.BigEndian.AppendUint32(nil, protocol3)
	body = append(body, "user\x00app\x00\x00"...)
	c.Write(append(binary.BigEndian.AppendUint32(nil, uint32(len(body)+4)), body...))
	if s := sqlstate(t, c); s != "28000" {
		t.Fatalf("sqlstate %s, want 28000", s)
	}
	noBackendConnection(t, e)
}

// CVE-2021-23214: bytes sent after the SSLRequest, before TLS, must never
// be relayed as if they came from the authenticated client.
func TestBytesInjectedBeforeTheHandshakeAreNotRelayed(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	injected := []byte("Q\x00\x00\x00\x14DROP TABLE t;\x00")
	c.Write(append(request(sslRequest), injected...))
	if b := readByte(t, c); b != 'S' {
		t.Fatalf("answer %q", b)
	}
	io.ReadAll(c) // the handshake fails and the proxy hangs up
	noBackendConnection(t, e)
}

func TestGSSEncRequestIsDeclinedThenTLS(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	c.Write(request(gssencRequest))
	if b := readByte(t, c); b != 'N' {
		t.Fatalf("answer %q, want 'N'", b)
	}
	c.Write(request(sslRequest))
	if b := readByte(t, c); b != 'S' {
		t.Fatalf("answer %q, want 'S'", b)
	}
	tc := tls.Client(c, clientTLS(e))
	roundTrip(t, tc, "after gssenc")
}

func TestDirectTLSNeedsALPN(t *testing.T) {
	e := start(t, nil)

	ok, err := tls.Dial("tcp", e.addr, clientTLS(e, "postgresql"))
	if err != nil {
		t.Fatal(err)
	}
	defer ok.Close()
	roundTrip(t, ok, "direct")

	// No ALPN: TLS completes, then the proxy hangs up without relaying.
	none, err := tls.Dial("tcp", e.addr, clientTLS(e))
	if err == nil {
		none.SetDeadline(time.Now().Add(5 * time.Second))
		if _, err := none.Write([]byte("x")); err == nil {
			if _, err := none.Read(make([]byte, 1)); err == nil {
				t.Fatal("direct TLS without ALPN was relayed")
			}
		}
		none.Close()
	}
	// Another protocol's ALPN: refused in the handshake.
	if c, err := tls.Dial("tcp", e.addr, clientTLS(e, "h2")); err == nil {
		c.Close()
		t.Fatal(`ALPN "h2" accepted`)
	}
	if n := e.be.accepted.Load(); n != 1 {
		t.Fatalf("%d backend connections, want 1", n)
	}
}

func TestCancelRequestIsForwardedVerbatim(t *testing.T) {
	e := start(t, nil)
	c := dial(t, e)
	msg := binary.BigEndian.AppendUint32(nil, 16)
	msg = binary.BigEndian.AppendUint32(msg, cancelRequest)
	msg = append(msg, 0, 0, 0, 42, 1, 2, 3, 4)
	c.Write(msg)
	deadline := time.Now().Add(5 * time.Second)
	for !bytes.Equal(e.be.received(), msg) {
		if time.Now().After(deadline) {
			t.Fatalf("backend got %v, want %v", e.be.received(), msg)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func TestSilentClientIsDisconnected(t *testing.T) {
	e := start(t, func(p *Proxy) { p.HandshakeTimeout = 200 * time.Millisecond })
	c := dial(t, e)
	t0 := time.Now()
	if _, err := c.Read(make([]byte, 1)); err == nil {
		t.Fatal("expected the proxy to hang up")
	}
	if d := time.Since(t0); d > 3*time.Second {
		t.Fatalf("hung up after %v", d)
	}
}

func TestConnectionLimit(t *testing.T) {
	e := start(t, func(p *Proxy) { p.MaxConns = 1 })
	first := dial(t, e)
	first.Write(request(sslRequest))
	readByte(t, first)
	tc := tls.Client(first, clientTLS(e))
	roundTrip(t, tc, "holding the only slot")

	second := dial(t, e)
	if s := sqlstate(t, second); s != "53300" {
		t.Fatalf("sqlstate %s, want 53300", s)
	}
}

// A fake server that answers every StartupMessage with authentication
// request `auth` (0 = AuthenticationOk, 10 = SASL).
func authServer(t *testing.T, auth uint32) string {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			var n [4]byte
			io.ReadFull(c, n[:])
			io.ReadFull(c, make([]byte, binary.BigEndian.Uint32(n[:])-4))
			msg := []byte{'R', 0, 0, 0, 8}
			c.Write(binary.BigEndian.AppendUint32(msg, auth))
			c.Close()
		}
	}()
	return l.Addr().String()
}

func TestTrustBackendIsDetected(t *testing.T) {
	if need, err := BackendRequiresPassword(authServer(t, 0)); err != nil || need {
		t.Fatalf("trust backend: need=%v err=%v", need, err)
	}
	if need, err := BackendRequiresPassword(authServer(t, 10)); err != nil || !need {
		t.Fatalf("SCRAM backend: need=%v err=%v", need, err)
	}
}
