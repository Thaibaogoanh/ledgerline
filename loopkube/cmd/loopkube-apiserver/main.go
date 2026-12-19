// loopkube-apiserver serves loopkube's REST API, keeping all state in
// loopdb.
//
//	loopkube-apiserver init    --dir DIR --san 10.0.0.5 --san api.local [--node node-1]...
//	loopkube-apiserver migrate --db HOST:PORT --admin-user U --admin-password-file F --api-user kube [--db-ca CA.pem]
//	loopkube-apiserver serve   --db HOST:PORT --db-user kube --db-password-file F [--db-ca CA.pem]
//	                           --tls-cert DIR/apiserver.pem --tls-key DIR/apiserver-key.pem
//	                           --tokens-file DIR/tokens
//	                           [--listen 127.0.0.1:6443] [--retain 100000] [--compact-every 1m]
//
// Passwords are read from a file ("-" for stdin), never from the command
// line, where any user of the machine could read them in /proc. With
// --db-ca the connection to loopdb is TLS (through loopdb-tls), verified
// against that CA.
//
// init makes the cluster's own CA, the API server's certificate (signed
// by it, for the --san names) and one random token per identity, in a new
// directory; it prints file names only, never a token.
//
// serve speaks TLS 1.3 only. Requests carry bearer tokens (--tokens-file
// holds only their SHA-256); the identities are admin, scheduler,
// controller and node:<name>. Plain HTTP exists for tests, and only on
// loopback (--insecure-http): a token over HTTP on a network is a token
// given away.
package main

import (
	"bufio"
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/pki"
	"loopkube/internal/store"
)

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	if len(os.Args) < 2 {
		usage()
	}
	var err error
	switch os.Args[1] {
	case "init":
		err = initCluster(os.Args[2:])
	case "migrate":
		err = migrate(os.Args[2:])
	case "serve":
		err = serve(os.Args[2:])
	default:
		usage()
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "loopkube-apiserver:", err)
		os.Exit(1)
	}
}

func usage() {
	fmt.Fprintln(os.Stderr, "usage: loopkube-apiserver init|migrate|serve [flags] (see -h)")
	os.Exit(2)
}

// readPassword reads the first line of a file, or of stdin for "-".
func readPassword(path string) (string, error) {
	if path == "" {
		return "", errors.New("a password file is required (use - for stdin)")
	}
	var r io.Reader = os.Stdin
	if path != "-" {
		f, err := os.Open(path)
		if err != nil {
			return "", err
		}
		defer f.Close()
		r = f
	}
	line, err := bufio.NewReader(io.LimitReader(r, 4096)).ReadString('\n')
	if err != nil && err != io.EOF {
		return "", err
	}
	line = strings.TrimRight(line, "\r\n")
	if line == "" {
		return "", fmt.Errorf("password file %s is empty", path)
	}
	return line, nil
}

func dbConfig(addr, user, passwordFile, caFile string) (pg.Config, error) {
	cfg := pg.Config{Addr: addr, User: user, DialTimeout: 5 * time.Second}
	if addr == "" || user == "" {
		return cfg, errors.New("--db and a user are required")
	}
	pw, err := readPassword(passwordFile)
	if err != nil {
		return cfg, err
	}
	cfg.Password = pw
	if caFile != "" {
		pem, err := os.ReadFile(caFile)
		if err != nil {
			return cfg, err
		}
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(pem) {
			return cfg, fmt.Errorf("%s holds no PEM certificate", caFile)
		}
		host, _, err := net.SplitHostPort(addr)
		if err != nil {
			return cfg, err
		}
		cfg.TLS = &tls.Config{RootCAs: pool, ServerName: host, MinVersion: tls.VersionTLS13}
	}
	return cfg, nil
}

func migrate(args []string) error {
	fs := flag.NewFlagSet("migrate", flag.ExitOnError)
	db := fs.String("db", "", "loopdb address host:port")
	adminUser := fs.String("admin-user", "", "loopdb superuser that will own the tables")
	adminPw := fs.String("admin-password-file", "", "file holding the admin password (- for stdin)")
	apiUser := fs.String("api-user", "", "loopdb user the API server runs as; gets SELECT, INSERT, UPDATE, DELETE on its tables only")
	ca := fs.String("db-ca", "", "CA certificate: connect with TLS verified against it")
	fs.Parse(args)
	if *apiUser == "" {
		return errors.New("--api-user is required")
	}
	cfg, err := dbConfig(*db, *adminUser, *adminPw, *ca)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	if err := store.Migrate(ctx, cfg, *apiUser); err != nil {
		return err
	}
	log.Printf("migrated; %s may use the loopkube tables", *apiUser)
	return nil
}

func serve(args []string) error {
	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	listen := fs.String("listen", "127.0.0.1:6443", "address to serve on")
	certFile := fs.String("tls-cert", "", "the API server's certificate (apiserver.pem from init)")
	keyFile := fs.String("tls-key", "", "its private key (apiserver-key.pem from init; mode 0600)")
	plain := fs.Bool("insecure-http", false, "serve plain HTTP instead of TLS: tests only, and only on a loopback address")
	db := fs.String("db", "", "loopdb address host:port")
	user := fs.String("db-user", "", "loopdb user")
	pwFile := fs.String("db-password-file", "", "file holding the password (- for stdin)")
	ca := fs.String("db-ca", "", "CA certificate: connect with TLS verified against it")
	retain := fs.Int64("retain", 100_000, "events kept for watches; a watcher further behind gets 410")
	compactEvery := fs.Duration("compact-every", time.Minute, "how often old events are compacted")
	maxConns := fs.Int("max-conns", 8, "loopdb connections at most")
	tokensFile := fs.String("tokens-file", "", `bearer tokens: lines "<sha256 hex of a token> <admin|scheduler|controller|node:NAME>"`)
	noAuth := fs.Bool("insecure-no-auth", false, "serve without authentication: every caller is admin (tests only)")
	fs.Parse(args)
	var tokens *apiserver.Tokens
	switch {
	case *tokensFile != "" && *noAuth:
		return errors.New("--tokens-file and --insecure-no-auth exclude each other")
	case *tokensFile != "":
		f, err := os.Open(*tokensFile)
		if err != nil {
			return err
		}
		tokens, err = apiserver.LoadTokens(f)
		f.Close()
		if err != nil {
			return err
		}
	case !*noAuth:
		return errors.New("--tokens-file is required (or --insecure-no-auth, for tests)")
	}
	tlsConf, err := serverTLS(*listen, *certFile, *keyFile, *plain)
	if err != nil {
		return err
	}
	cfg, err := dbConfig(*db, *user, *pwFile, *ca)
	if err != nil {
		return err
	}
	st := store.New(store.Options{DB: cfg, MaxConns: *maxConns, Retain: *retain})
	defer st.Close()

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		return err
	}
	if tlsConf != nil {
		ln = tls.NewListener(ln, tlsConf)
	} else {
		log.Printf("WARNING: plain HTTP (--insecure-http): tests only")
	}
	// Tests and scripts read the real address from this line (port 0).
	log.Printf("listening on %s", ln.Addr())

	srv := apiserver.New(st)
	srv.Tokens = tokens
	if tokens == nil {
		log.Printf("WARNING: no authentication (--insecure-no-auth): anyone who reaches %s is admin", ln.Addr())
	}
	hs := &http.Server{
		Handler:           srv,
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       30 * time.Second,
		// Longer than the longest watch.
		WriteTimeout:   srv.MaxWatch + 30*time.Second,
		IdleTimeout:    2 * time.Minute,
		MaxHeaderBytes: 64 << 10,
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	// Requests inherit ctx: on a signal, waiting watches answer at once
	// (no events, the version to continue from) instead of holding up
	// shutdown.
	hs.BaseContext = func(net.Listener) context.Context { return ctx }
	go func() {
		t := time.NewTicker(*compactEvery)
		defer t.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-t.C:
				if err := st.Compact(ctx); err != nil {
					log.Printf("compact: %v", err)
				}
			}
		}
	}()
	errc := make(chan error, 1)
	go func() { errc <- hs.Serve(ln) }()
	select {
	case err := <-errc:
		return err
	case <-ctx.Done():
	}
	log.Printf("shutting down")
	shutdown, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	return hs.Shutdown(shutdown)
}

// serverTLS checks how serve is asked to listen: TLS with a certificate
// and a key nobody else can read, or, for tests, plain HTTP on loopback.
func serverTLS(listen, certFile, keyFile string, plain bool) (*tls.Config, error) {
	host, _, err := net.SplitHostPort(listen)
	if err != nil {
		return nil, fmt.Errorf("--listen: %w", err)
	}
	if plain {
		if certFile != "" || keyFile != "" {
			return nil, errors.New("--insecure-http and --tls-cert/--tls-key exclude each other")
		}
		if !client.Loopback(host) {
			return nil, fmt.Errorf("--insecure-http only on a loopback address, not %q: tokens would cross the network in clear text", host)
		}
		return nil, nil
	}
	if certFile == "" || keyFile == "" {
		return nil, errors.New("--tls-cert and --tls-key are required (from `loopkube-apiserver init`; --insecure-http on loopback is for tests)")
	}
	if err := pki.CheckPrivate(keyFile); err != nil {
		return nil, fmt.Errorf("--tls-key: %w", err)
	}
	cert, err := tls.LoadX509KeyPair(certFile, keyFile)
	if err != nil {
		return nil, fmt.Errorf("--tls-cert/--tls-key: %w", err)
	}
	return &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13}, nil
}

// listFlag collects a repeatable flag.
type listFlag []string

func (l *listFlag) String() string     { return strings.Join(*l, ",") }
func (l *listFlag) Set(v string) error { *l = append(*l, v); return nil }

func initCluster(args []string) error {
	fs := flag.NewFlagSet("init", flag.ExitOnError)
	dir := fs.String("dir", "", "new (or empty) directory for the CA, the API server's certificate and the tokens")
	name := fs.String("name", "loopkube-ca", "the CA's name")
	var sans, nodes listFlag
	fs.Var(&sans, "san", "a DNS name or IP address clients reach the API server at (repeatable)")
	fs.Var(&nodes, "node", "a node to make a token for (repeatable)")
	fs.Parse(args)
	if *dir == "" {
		return errors.New("--dir is required")
	}
	o := pki.InitOptions{Name: *name}
	for _, san := range sans {
		if ip := net.ParseIP(san); ip != nil {
			o.IPs = append(o.IPs, ip)
		} else if err := api.ValidName(san); err == nil {
			o.DNSNames = append(o.DNSNames, san)
		} else {
			return fmt.Errorf("--san %q is neither an IP address nor a DNS name", san)
		}
	}
	if len(sans) == 0 {
		return errors.New("--san is required (e.g. --san 127.0.0.1 --san localhost): the names clients will use")
	}
	for _, n := range nodes {
		if err := api.ValidName(n); err != nil {
			return fmt.Errorf("--node: %v", err)
		}
	}
	o.Nodes = nodes
	files, err := pki.Init(*dir, o)
	if err != nil {
		return err
	}
	for _, f := range files {
		fmt.Printf("wrote %s\n", filepath.Join(*dir, f))
	}
	fmt.Printf("give each component only its own token-* file and %s; keep %s off the API server's machine once done\n", pki.CAFile, pki.CAKeyFile)
	return nil
}
