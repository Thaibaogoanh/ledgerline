// loopdb-tls puts TLS in front of loopdb-server, which has none.
//
// Plain TLS terminators (stunnel, HAProxy) cannot do this for PostgreSQL
// clients: the protocol asks for TLS in plaintext first (an 8-byte
// SSLRequest, answered 'S'), and only PostgreSQL 17 clients can start TLS
// directly. This program speaks that negotiation and nothing else; the
// cryptography is Go's crypto/tls. See docs/loopdb/15-tls.md.
package main

import (
	"crypto/tls"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"sync"
	"time"
)

const (
	sslRequest    = 80877103
	gssencRequest = 80877104
	cancelRequest = 80877102
	protocol3     = 196608

	// First byte of a TLS record carrying a handshake message (ClientHello).
	tlsHandshakeRecord = 0x16

	// ALPN name PostgreSQL 17 registered; required for direct TLS.
	alpnPostgres = "postgresql"
)

// Proxy accepts PostgreSQL clients, insists on TLS, and relays the
// decrypted stream to a loopdb-server.
type Proxy struct {
	Backend          string        // loopdb-server address, e.g. 127.0.0.1:5433
	TLS              *tls.Config   // must offer ALPN "postgresql"
	HandshakeTimeout time.Duration // from accept until TLS is up
	MaxConns         int
	Log              *log.Logger

	once sync.Once
	sem  chan struct{}
}

// Config is the TLS configuration loopdb-tls serves with.
func Config(cert tls.Certificate) *tls.Config {
	return &tls.Config{
		Certificates: []tls.Certificate{cert},
		// PostgreSQL's own default floor (ssl_min_protocol_version).
		MinVersion: tls.VersionTLS12,
		NextProtos: []string{alpnPostgres},
	}
}

// Serve accepts until the listener is closed.
func (p *Proxy) Serve(l net.Listener) error {
	p.once.Do(func() { p.sem = make(chan struct{}, p.MaxConns) })
	for {
		c, err := l.Accept()
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return nil
			}
			// Out of file descriptors, a reset before accept: keep serving.
			p.Log.Printf("accept: %v", err)
			time.Sleep(50 * time.Millisecond)
			continue
		}
		select {
		case p.sem <- struct{}{}:
			go func() {
				defer func() { <-p.sem }()
				p.handle(c)
			}()
		default:
			// Refused before any TLS work: a flood costs us no handshakes.
			go refuse(c, "53300", "sorry, too many clients already")
		}
	}
}

func (p *Proxy) handle(raw net.Conn) {
	defer raw.Close()
	peer := raw.RemoteAddr()
	// One deadline for the whole negotiation: a client that sends nothing,
	// or stalls mid-handshake, does not keep a slot.
	raw.SetDeadline(time.Now().Add(p.HandshakeTimeout))
	client, err := p.negotiate(raw)
	if err != nil {
		p.Log.Printf("%v: %v", peer, err)
		return
	}
	if client == nil {
		return // answered without TLS (cancel request, refusal)
	}
	defer client.Close()

	backend, err := net.DialTimeout("tcp", p.Backend, 5*time.Second)
	if err != nil {
		p.Log.Printf("%v: backend: %v", peer, err)
		writeError(client, "08006", "loopdb-tls: cannot reach the database")
		return
	}
	defer backend.Close()
	raw.SetDeadline(time.Time{}) // loopdb enforces its own login timeout
	relay(client, backend)
}

// negotiate reads the client's opening requests and returns a TLS
// connection, or nil if the conversation ended without one.
func (p *Proxy) negotiate(raw net.Conn) (*tls.Conn, error) {
	// A client may ask for GSS encryption first, then for TLS: two rounds.
	for round := 0; round < 2; round++ {
		var first [1]byte
		if _, err := io.ReadFull(raw, first[:]); err != nil {
			return nil, err
		}
		if first[0] == tlsHandshakeRecord {
			return p.directTLS(raw, first[0])
		}
		var rest [7]byte
		if _, err := io.ReadFull(raw, rest[:]); err != nil {
			return nil, err
		}
		header := append(first[:], rest[:]...)
		length := binary.BigEndian.Uint32(header[0:4])
		code := binary.BigEndian.Uint32(header[4:8])
		switch {
		case length == 8 && code == sslRequest:
			if _, err := raw.Write([]byte{'S'}); err != nil {
				return nil, err
			}
			// raw is read with no buffer in between: bytes a man in the
			// middle slipped in after the SSLRequest become part of the TLS
			// handshake and fail it, instead of being relayed as if they
			// came from the client (PostgreSQL's CVE-2021-23214).
			t := tls.Server(raw, p.TLS)
			if err := t.Handshake(); err != nil {
				return nil, fmt.Errorf("TLS handshake: %w", err)
			}
			return t, nil
		case length == 8 && code == gssencRequest:
			if _, err := raw.Write([]byte{'N'}); err != nil {
				return nil, err
			}
		case length == 16 && code == cancelRequest:
			// Cancel requests travel in plaintext in PostgreSQL too; they
			// carry only a process id and a random key.
			var key [8]byte
			if _, err := io.ReadFull(raw, key[:]); err != nil {
				return nil, err
			}
			return nil, p.forwardCancel(append(header, key[:]...))
		default:
			// A StartupMessage in the clear (sslmode=disable or prefer
			// against a server it thinks has no TLS). Refused before the
			// password exchange, so no credential crosses unencrypted.
			refuse(raw, "28000", "loopdb-tls: connections must use TLS (sslmode=require or verify-full)")
			return nil, nil
		}
	}
	return nil, errors.New("too many negotiation requests")
}

// directTLS: PostgreSQL 17's sslnegotiation=direct, TLS from the first
// byte. ALPN "postgresql" is mandatory there, so that a TLS connection
// meant for another protocol cannot be replayed into this one.
func (p *Proxy) directTLS(raw net.Conn, first byte) (*tls.Conn, error) {
	t := tls.Server(&prefixConn{Conn: raw, prefix: []byte{first}}, p.TLS)
	if err := t.Handshake(); err != nil {
		return nil, fmt.Errorf("direct TLS handshake: %w", err)
	}
	if t.ConnectionState().NegotiatedProtocol != alpnPostgres {
		return nil, errors.New(`direct TLS without ALPN "postgresql"`)
	}
	return t, nil
}

func (p *Proxy) forwardCancel(msg []byte) error {
	b, err := net.DialTimeout("tcp", p.Backend, 5*time.Second)
	if err != nil {
		return fmt.Errorf("cancel: %w", err)
	}
	defer b.Close()
	_, err = b.Write(msg)
	return err
}

// relay copies both ways until either side closes, then closes both.
func relay(client, backend net.Conn) {
	done := make(chan struct{}, 2)
	go func() { io.Copy(backend, client); done <- struct{}{} }()
	go func() { io.Copy(client, backend); done <- struct{}{} }()
	<-done
	client.Close()
	backend.Close()
	<-done
}

// refuse answers with an ErrorResponse and hangs up so that the client can
// read it. Closing a socket that still holds unread input sends a TCP RST,
// and on receiving it Windows discards data the client has not read yet:
// the client would see "connection reset" instead of the reason. So: read
// what has arrived, answer, close our sending side, and wait briefly for
// the client to close first.
func refuse(c net.Conn, sqlstate, message string) {
	defer c.Close()
	c.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
	c.Read(make([]byte, 16<<10))
	c.SetWriteDeadline(time.Now().Add(time.Second))
	writeError(c, sqlstate, message)
	if tc, ok := c.(*net.TCPConn); ok {
		tc.CloseWrite()
	}
	c.SetReadDeadline(time.Now().Add(time.Second))
	io.Copy(io.Discard, io.LimitReader(c, 64<<10))
}

// writeError sends a FATAL ErrorResponse, as PostgreSQL does before closing.
func writeError(w io.Writer, sqlstate, message string) {
	var body []byte
	for _, f := range []struct {
		tag byte
		val string
	}{{'S', "FATAL"}, {'V', "FATAL"}, {'C', sqlstate}, {'M', message}} {
		body = append(body, f.tag)
		body = append(body, f.val...)
		body = append(body, 0)
	}
	body = append(body, 0)
	msg := []byte{'E', 0, 0, 0, 0}
	binary.BigEndian.PutUint32(msg[1:], uint32(len(body)+4))
	w.Write(append(msg, body...))
}

// prefixConn gives back a byte already read from the connection.
type prefixConn struct {
	net.Conn
	prefix []byte
}

func (c *prefixConn) Read(b []byte) (int, error) {
	if len(c.prefix) > 0 {
		n := copy(b, c.prefix)
		c.prefix = c.prefix[n:]
		return n, nil
	}
	return c.Conn.Read(b)
}

// BackendRequiresPassword asks the backend for a login as a made-up user
// and reports whether it wants a password. loopdb without --auth-file
// answers AuthenticationOk ("trust"): it listens on loopback only because
// everyone who can reach it gets in, and putting it behind this proxy
// would publish it to the network.
func BackendRequiresPassword(addr string) (bool, error) {
	c, err := net.DialTimeout("tcp", addr, 5*time.Second)
	if err != nil {
		return false, err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(5 * time.Second))
	body := binary.BigEndian.AppendUint32(nil, protocol3)
	body = append(body, "user\x00loopdb_tls_probe\x00\x00"...)
	msg := binary.BigEndian.AppendUint32(nil, uint32(len(body)+4))
	if _, err := c.Write(append(msg, body...)); err != nil {
		return false, err
	}
	var head [5]byte
	if _, err := io.ReadFull(c, head[:]); err != nil {
		return false, err
	}
	n := binary.BigEndian.Uint32(head[1:])
	if head[0] != 'R' || n < 8 {
		return false, fmt.Errorf("unexpected answer %q to a startup message", head[0])
	}
	var auth [4]byte
	if _, err := io.ReadFull(c, auth[:]); err != nil {
		return false, err
	}
	return binary.BigEndian.Uint32(auth[:]) != 0, nil // 0 = AuthenticationOk
}
