package pki

import (
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

// The files Init writes in its directory.
const (
	CAFile        = "ca.pem"            // trust this (0644)
	CAKeyFile     = "ca-key.pem"        // signs certificates; keep offline (0600)
	ServerFile    = "apiserver.pem"     // --tls-cert (0644)
	ServerKeyFile = "apiserver-key.pem" // --tls-key (0600)
	TokensFile    = "tokens"            // --tokens-file: hashes only (0600)
)

// TokenFile is where Init puts an identity's token: token-admin,
// token-scheduler, token-controller, token-node-<name>. One file each, so
// each component can be given its own and nothing more.
func TokenFile(identity string) string {
	return "token-" + strings.Replace(identity, ":", "-", 1)
}

type InitOptions struct {
	Name                       string   // the CA's name, e.g. "loopkube-ca"
	DNSNames                   []string // the API server's names in its certificate
	IPs                        []net.IP // and its addresses
	Nodes                      []string // one node:<name> token each
	Now                        time.Time
	CAValidity, ServerValidity time.Duration
}

// Init makes a new cluster's CA, the API server's certificate and one
// token per identity in dir, which must not exist or be empty. It returns
// the names of the files written; it never prints, returns or logs a
// token or a key.
func Init(dir string, o InitOptions) ([]string, error) {
	if o.Name == "" {
		o.Name = "loopkube-ca"
	}
	if o.Now.IsZero() {
		o.Now = time.Now()
	}
	if o.CAValidity == 0 {
		o.CAValidity = 10 * 365 * 24 * time.Hour
	}
	if o.ServerValidity == 0 {
		o.ServerValidity = 365 * 24 * time.Hour
	}
	ids := []string{"admin", "scheduler", "controller"}
	seen := map[string]bool{}
	for _, n := range o.Nodes {
		if n == "" || strings.ContainsAny(n, "/\\: \t") || seen[n] {
			return nil, fmt.Errorf("bad or repeated node name %q", n)
		}
		seen[n] = true
		ids = append(ids, "node:"+n)
	}
	if err := os.Mkdir(dir, 0o700); err != nil {
		if !errors.Is(err, os.ErrExist) {
			return nil, err
		}
		ents, err := os.ReadDir(dir)
		if err != nil {
			return nil, err
		}
		if len(ents) != 0 {
			return nil, fmt.Errorf("%s is not empty: init never overwrites a cluster's keys", dir)
		}
	}
	ca, err := NewCA(o.Name, o.Now, o.CAValidity)
	if err != nil {
		return nil, err
	}
	caKey, err := ca.KeyPEM()
	if err != nil {
		return nil, err
	}
	cert, key, err := ca.IssueServer("loopkube-apiserver", o.DNSNames, o.IPs, o.Now, o.ServerValidity)
	if err != nil {
		return nil, err
	}
	type file struct {
		name string
		data []byte
		perm os.FileMode
	}
	files := []file{
		{CAFile, ca.CertPEM(), 0o644},
		{CAKeyFile, caKey, 0o600},
		{ServerFile, cert, 0o644},
		{ServerKeyFile, key, 0o600},
	}
	var hashes strings.Builder
	hashes.WriteString("# <sha256 of the token> <identity>; the tokens themselves are in token-*\n")
	for _, id := range ids {
		tok, err := NewToken()
		if err != nil {
			return nil, err
		}
		fmt.Fprintf(&hashes, "%s %s\n", HashToken(tok), id)
		files = append(files, file{TokenFile(id), []byte(tok + "\n"), 0o600})
	}
	files = append(files, file{TokensFile, []byte(hashes.String()), 0o600})
	var written []string
	for _, f := range files {
		if err := WriteNew(filepath.Join(dir, f.name), f.data, f.perm); err != nil {
			return written, err
		}
		written = append(written, f.name)
	}
	return written, nil
}

// CheckPrivate refuses a key or token file others may read (as ssh does):
// a secret left readable by everyone is a secret no more. On Windows the
// permission bits mean nothing, so nothing is checked there.
func CheckPrivate(path string) error {
	fi, err := os.Stat(path)
	if err != nil {
		return err
	}
	if runtime.GOOS != "windows" && fi.Mode().Perm()&0o077 != 0 {
		return fmt.Errorf("%s is readable by others (mode %04o): chmod 600 it", path, fi.Mode().Perm())
	}
	return nil
}
