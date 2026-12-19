package client

import (
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
	"time"

	"loopkube/internal/pki"
)

// DefaultAPI is where the API server listens unless told otherwise.
const DefaultAPI = "https://127.0.0.1:6443"

// Load makes a client the way every loopkube program does: the token from
// a file (a command line is readable by every user of the machine, in
// /proc), and, for https, trust in the cluster's own CA and nothing else.
//
// A token is a password: it is never sent in clear text where anyone but
// this machine could read it. Plain http is refused unless the API server
// is on loopback.
func Load(apiURL, tokenFile, caFile string) (*Client, error) {
	u, err := url.Parse(apiURL)
	if err != nil || u.Host == "" {
		return nil, fmt.Errorf("--api %q is not a URL like %s", apiURL, DefaultAPI)
	}
	if tokenFile == "" {
		return nil, errors.New("--token-file is required")
	}
	var tlsConf *tls.Config
	switch u.Scheme {
	case "https":
		if caFile == "" {
			return nil, errors.New("--ca is required for https: the cluster's CA certificate (ca.pem from `loopkube-apiserver init`)")
		}
		pem, err := os.ReadFile(caFile)
		if err != nil {
			return nil, fmt.Errorf("--ca: %w", err)
		}
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(pem) {
			return nil, fmt.Errorf("--ca %s holds no PEM certificate", caFile)
		}
		// RootCAs set: the system's roots are not used at all.
		tlsConf = &tls.Config{RootCAs: pool, MinVersion: tls.VersionTLS13}
	case "http":
		if !Loopback(u.Hostname()) {
			return nil, fmt.Errorf("refusing to send a token over plain http to %s: use https (only loopback may go without)", u.Host)
		}
	default:
		return nil, fmt.Errorf("--api %q: scheme must be https (or http on loopback)", apiURL)
	}
	if err := pki.CheckPrivate(tokenFile); err != nil {
		return nil, fmt.Errorf("--token-file: %w", err)
	}
	raw, err := os.ReadFile(tokenFile)
	if err != nil {
		return nil, fmt.Errorf("--token-file: %w", err)
	}
	token := strings.TrimSpace(string(raw))
	if token == "" {
		return nil, errors.New("the token file is empty")
	}
	c := New(strings.TrimRight(apiURL, "/"), token)
	if tlsConf != nil {
		tr := http.DefaultTransport.(*http.Transport).Clone()
		tr.TLSClientConfig = tlsConf
		c.HTTP = &http.Client{Transport: tr, Timeout: 90 * time.Second}
	}
	return c, nil
}

// Loopback: "localhost" or a loopback address (127.0.0.0/8, ::1).
func Loopback(host string) bool {
	if host == "localhost" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}
