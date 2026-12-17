// Package pg is a minimal PostgreSQL wire-protocol client, written for
// loopkube against loopdb: startup, SCRAM-SHA-256, TLS through loopdb-tls,
// and the extended query protocol with text-format parameters and results.
// It uses only the standard library.
//
// One Conn is one session and is not safe for concurrent use.
package pg

import (
	"bufio"
	"context"
	"crypto/tls"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"strconv"
	"time"
)

type Config struct {
	Addr     string // host:port
	User     string
	Password string
	Database string
	// TLS, if set, is required: a server that answers the SSLRequest with
	// 'N' is refused rather than spoken to in the clear.
	TLS *tls.Config
	// DialTimeout bounds connecting and logging in (default 10 s).
	DialTimeout time.Duration
}

// Error is an ErrorResponse from the server.
type Error struct {
	Severity string
	Code     string // SQLSTATE, e.g. 23505, 40001
	Message  string
	Detail   string
}

func (e *Error) Error() string {
	if e.Detail != "" {
		return fmt.Sprintf("%s %s: %s (%s)", e.Severity, e.Code, e.Message, e.Detail)
	}
	return fmt.Sprintf("%s %s: %s", e.Severity, e.Code, e.Message)
}

// IsCode reports whether err is a server error with this SQLSTATE.
func IsCode(err error, code string) bool {
	var e *Error
	return errors.As(err, &e) && e.Code == code
}

// Result of one statement. A NULL is a nil entry.
type Result struct {
	Columns []string
	Rows    [][]*string
	Tag     string // CommandComplete, e.g. "UPDATE 1"
}

// Affected is the row count at the end of the command tag.
func (r *Result) Affected() int64 {
	for i := len(r.Tag) - 1; i >= 0; i-- {
		if r.Tag[i] == ' ' {
			n, _ := strconv.ParseInt(r.Tag[i+1:], 10, 64)
			return n
		}
	}
	return 0
}

type Conn struct {
	net    net.Conn
	r      *bufio.Reader
	out    []byte
	status byte // transaction status from ReadyForQuery: I, T or E
	broken error
}

const (
	protocolVersion = 196608 // 3.0
	sslRequestCode  = 80877103
)

// Connect dials, optionally starts TLS, and logs in.
func Connect(ctx context.Context, cfg Config) (*Conn, error) {
	timeout := cfg.DialTimeout
	if timeout == 0 {
		timeout = 10 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	var d net.Dialer
	raw, err := d.DialContext(ctx, "tcp", cfg.Addr)
	if err != nil {
		return nil, err
	}
	deadline, _ := ctx.Deadline()
	raw.SetDeadline(deadline)
	c := &Conn{net: raw, r: bufio.NewReader(raw)}
	if err := c.startup(ctx, cfg); err != nil {
		c.net.Close()
		return nil, err
	}
	c.net.SetDeadline(time.Time{})
	return c, nil
}

func (c *Conn) startup(ctx context.Context, cfg Config) error {
	if cfg.TLS != nil {
		var req [8]byte
		binary.BigEndian.PutUint32(req[0:], 8)
		binary.BigEndian.PutUint32(req[4:], sslRequestCode)
		if _, err := c.net.Write(req[:]); err != nil {
			return err
		}
		answer, err := c.r.ReadByte()
		if err != nil {
			return err
		}
		if answer != 'S' {
			return errors.New("pg: server refused TLS")
		}
		// Nothing may have been buffered after the 'S': a man in the middle
		// could have injected plaintext there (CVE-2021-23222).
		if c.r.Buffered() != 0 {
			return errors.New("pg: unexpected data after the TLS answer")
		}
		tc := tls.Client(c.net, cfg.TLS)
		if err := tc.HandshakeContext(ctx); err != nil {
			return err
		}
		c.net = tc
		c.r = bufio.NewReader(tc)
	}
	body := []byte{}
	body = binary.BigEndian.AppendUint32(body, protocolVersion)
	for _, kv := range [][2]string{
		{"user", cfg.User}, {"database", cfg.Database}, {"client_encoding", "UTF8"},
	} {
		if kv[1] == "" {
			continue
		}
		body = append(append(append(append(body, kv[0]...), 0), kv[1]...), 0)
	}
	body = append(body, 0)
	msg := binary.BigEndian.AppendUint32(nil, uint32(len(body)+4))
	if _, err := c.net.Write(append(msg, body...)); err != nil {
		return err
	}
	var sc *scram
	for {
		kind, payload, err := c.receive()
		if err != nil {
			return err
		}
		switch kind {
		case 'R':
			if len(payload) < 4 {
				return errors.New("pg: short authentication message")
			}
			code := binary.BigEndian.Uint32(payload)
			data := payload[4:]
			switch code {
			case 0: // AuthenticationOk
				if cfg.Password != "" && sc == nil {
					// The server let us in without asking for the password
					// (trust): it never proved it knows it either.
					return errors.New("pg: server did not authenticate (trust); refusing")
				}
			case 10: // SASL: list of mechanisms
				if !containsMechanism(data, "SCRAM-SHA-256") {
					return errors.New("pg: server does not offer SCRAM-SHA-256")
				}
				if sc, err = newScram("", cfg.Password); err != nil {
					return err
				}
				first := sc.clientFirst()
				m := append([]byte("SCRAM-SHA-256"), 0)
				m = binary.BigEndian.AppendUint32(m, uint32(len(first)))
				c.queue('p', append(m, first...))
				if err := c.flush(); err != nil {
					return err
				}
			case 11: // SASL continue: server-first-message
				if sc == nil {
					return errors.New("pg: SASL continue before SASL start")
				}
				final, err := sc.clientFinal(string(data))
				if err != nil {
					return err
				}
				c.queue('p', []byte(final))
				if err := c.flush(); err != nil {
					return err
				}
			case 12: // SASL final: server signature
				if sc == nil {
					return errors.New("pg: SASL final before SASL start")
				}
				if err := sc.verify(string(data)); err != nil {
					return err
				}
			default:
				// Cleartext (3) and MD5 (5) are refused: never send a
				// password, or a replayable hash of it, to the server.
				return fmt.Errorf("pg: unsupported authentication method %d", code)
			}
		case 'E':
			return parseError(payload)
		case 'Z':
			if sc == nil && cfg.Password != "" {
				return errors.New("pg: logged in without SCRAM")
			}
			c.status = firstByte(payload)
			return nil
		case 'S', 'K', 'N': // ParameterStatus, BackendKeyData, Notice
		default:
			return fmt.Errorf("pg: unexpected message %q during startup", kind)
		}
	}
}

func containsMechanism(list []byte, name string) bool {
	for len(list) > 0 {
		i := 0
		for i < len(list) && list[i] != 0 {
			i++
		}
		if string(list[:i]) == name {
			return true
		}
		if i >= len(list) {
			break
		}
		list = list[i+1:]
	}
	return false
}

// Exec runs one statement with $1.. parameters through the extended
// protocol: Parse, Bind, Describe, Execute, Sync in one write. Arguments
// may be nil, string, bool, int, int64 or []byte (sent as text).
func (c *Conn) Exec(ctx context.Context, sql string, args ...any) (*Result, error) {
	if c.broken != nil {
		return nil, c.broken
	}
	params := make([]*string, len(args))
	for i, a := range args {
		v, err := text(a)
		if err != nil {
			return nil, fmt.Errorf("pg: argument $%d: %w", i+1, err)
		}
		params[i] = v
	}
	if deadline, ok := ctx.Deadline(); ok {
		c.net.SetDeadline(deadline)
		defer c.net.SetDeadline(time.Time{})
	}
	// Parse: unnamed statement, parameter types left to the server.
	p := append(append([]byte{0}, sql...), 0)
	p = binary.BigEndian.AppendUint16(p, 0)
	c.queue('P', p)
	// Bind: unnamed portal, all parameters text, all results text.
	b := []byte{0, 0}
	b = binary.BigEndian.AppendUint16(b, 0)
	b = binary.BigEndian.AppendUint16(b, uint16(len(params)))
	for _, v := range params {
		if v == nil {
			b = binary.BigEndian.AppendUint32(b, 0xFFFFFFFF)
			continue
		}
		b = binary.BigEndian.AppendUint32(b, uint32(len(*v)))
		b = append(b, *v...)
	}
	b = binary.BigEndian.AppendUint16(b, 0)
	c.queue('B', b)
	c.queue('D', []byte{'P', 0})
	c.queue('E', []byte{0, 0, 0, 0, 0})
	c.queue('S', nil)
	if err := c.flush(); err != nil {
		return nil, c.fail(err)
	}
	result := &Result{}
	var serverErr error
	for {
		kind, payload, err := c.receive()
		if err != nil {
			return nil, c.fail(err)
		}
		switch kind {
		case '1', '2', 'n', 'N', 'S': // ParseComplete, BindComplete, NoData, Notice, ParameterStatus
		case 'T':
			cols, err := parseRowDescription(payload)
			if err != nil {
				return nil, c.fail(err)
			}
			result.Columns = cols
		case 'D':
			row, err := parseDataRow(payload)
			if err != nil {
				return nil, c.fail(err)
			}
			result.Rows = append(result.Rows, row)
		case 'C':
			result.Tag = cString(payload)
		case 'I': // EmptyQueryResponse
		case 'E':
			// The server now skips everything up to Sync and then sends
			// ReadyForQuery; keep reading to stay in step.
			serverErr = parseError(payload)
		case 'Z':
			c.status = firstByte(payload)
			if serverErr != nil {
				return nil, serverErr
			}
			return result, nil
		default:
			return nil, c.fail(fmt.Errorf("pg: unexpected message %q", kind))
		}
	}
}

// InTransaction reports the server's transaction state after the last
// statement: true inside BEGIN (including a failed one).
func (c *Conn) InTransaction() bool { return c.status == 'T' || c.status == 'E' }

// Broken reports whether the connection can no longer be used.
func (c *Conn) Broken() bool { return c.broken != nil }

func (c *Conn) Close() error {
	if c.broken == nil {
		c.queue('X', nil)
		c.flush()
	}
	c.broken = errors.New("pg: connection closed")
	return c.net.Close()
}

func (c *Conn) fail(err error) error {
	if c.broken == nil {
		c.broken = fmt.Errorf("pg: connection broken: %w", err)
		c.net.Close()
	}
	return c.broken
}

func text(a any) (*string, error) {
	var s string
	switch v := a.(type) {
	case nil:
		return nil, nil
	case string:
		s = v
	case []byte:
		s = string(v)
	case bool:
		s = strconv.FormatBool(v)
	case int:
		s = strconv.Itoa(v)
	case int64:
		s = strconv.FormatInt(v, 10)
	default:
		return nil, fmt.Errorf("unsupported type %T", a)
	}
	return &s, nil
}

func (c *Conn) queue(kind byte, payload []byte) {
	c.out = append(c.out, kind)
	c.out = binary.BigEndian.AppendUint32(c.out, uint32(len(payload)+4))
	c.out = append(c.out, payload...)
}

func (c *Conn) flush() error {
	_, err := c.net.Write(c.out)
	c.out = c.out[:0]
	return err
}

// maxMessage bounds what a server can make us allocate.
const maxMessage = 64 << 20

func (c *Conn) receive() (byte, []byte, error) {
	var header [5]byte
	if _, err := io.ReadFull(c.r, header[:]); err != nil {
		return 0, nil, err
	}
	length := binary.BigEndian.Uint32(header[1:])
	if length < 4 || length > maxMessage {
		return 0, nil, fmt.Errorf("pg: bad message length %d", length)
	}
	payload := make([]byte, length-4)
	if _, err := io.ReadFull(c.r, payload); err != nil {
		return 0, nil, err
	}
	return header[0], payload, nil
}

func parseError(payload []byte) error {
	e := &Error{}
	for len(payload) > 0 && payload[0] != 0 {
		field := payload[0]
		value := cString(payload[1:])
		if 1+len(value)+1 > len(payload) {
			break // a field without its NUL: keep what was read
		}
		payload = payload[1+len(value)+1:]
		switch field {
		case 'S':
			e.Severity = value
		case 'V':
			e.Severity = value
		case 'C':
			e.Code = value
		case 'M':
			e.Message = value
		case 'D':
			e.Detail = value
		}
	}
	return e
}

func parseRowDescription(p []byte) ([]string, error) {
	if len(p) < 2 {
		return nil, errors.New("pg: short RowDescription")
	}
	n := int(binary.BigEndian.Uint16(p))
	p = p[2:]
	cols := make([]string, 0, n)
	for i := 0; i < n; i++ {
		name := cString(p)
		if len(p) < len(name)+1+18 {
			return nil, errors.New("pg: short RowDescription")
		}
		p = p[len(name)+1+18:] // table oid, column, type oid, size, modifier, format
		cols = append(cols, name)
	}
	return cols, nil
}

func parseDataRow(p []byte) ([]*string, error) {
	if len(p) < 2 {
		return nil, errors.New("pg: short DataRow")
	}
	n := int(binary.BigEndian.Uint16(p))
	p = p[2:]
	row := make([]*string, n)
	for i := 0; i < n; i++ {
		if len(p) < 4 {
			return nil, errors.New("pg: short DataRow")
		}
		size := int32(binary.BigEndian.Uint32(p))
		p = p[4:]
		if size < 0 {
			continue
		}
		if int(size) > len(p) {
			return nil, errors.New("pg: short DataRow")
		}
		v := string(p[:size])
		row[i] = &v
		p = p[size:]
	}
	return row, nil
}

func cString(p []byte) string {
	for i, b := range p {
		if b == 0 {
			return string(p[:i])
		}
	}
	return string(p)
}

func firstByte(p []byte) byte {
	if len(p) == 0 {
		return 0
	}
	return p[0]
}
