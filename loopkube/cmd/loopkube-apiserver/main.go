// loopkube-apiserver serves loopkube's REST API, keeping all state in
// loopdb.
//
//	loopkube-apiserver migrate --db HOST:PORT --admin-user U --admin-password-file F --api-user kube [--db-ca CA.pem]
//	loopkube-apiserver serve   --db HOST:PORT --db-user kube --db-password-file F [--db-ca CA.pem]
//	                           [--listen 127.0.0.1:6443] [--retain 100000] [--compact-every 1m]
//
// Passwords are read from a file ("-" for stdin), never from the command
// line, where any user of the machine could read them in /proc. With
// --db-ca the connection to loopdb is TLS (through loopdb-tls), verified
// against that CA.
//
// Requests carry bearer tokens (--tokens-file holds only their SHA-256).
// B2 knows two identities, admin and node:<name>; B6 adds TLS and the
// scheduler and controller identities. Until then keep --listen on
// loopback: tokens over plain HTTP can be sniffed.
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
	"strings"
	"syscall"
	"time"

	"loopkube/internal/apiserver"
	"loopkube/internal/pg"
	"loopkube/internal/store"
)

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	if len(os.Args) < 2 {
		usage()
	}
	var err error
	switch os.Args[1] {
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
	fmt.Fprintln(os.Stderr, "usage: loopkube-apiserver migrate|serve [flags] (see -h)")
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
	listen := fs.String("listen", "127.0.0.1:6443", "HTTP address (keep it on loopback until B6 adds TLS and tokens)")
	db := fs.String("db", "", "loopdb address host:port")
	user := fs.String("db-user", "", "loopdb user")
	pwFile := fs.String("db-password-file", "", "file holding the password (- for stdin)")
	ca := fs.String("db-ca", "", "CA certificate: connect with TLS verified against it")
	retain := fs.Int64("retain", 100_000, "events kept for watches; a watcher further behind gets 410")
	compactEvery := fs.Duration("compact-every", time.Minute, "how often old events are compacted")
	maxConns := fs.Int("max-conns", 8, "loopdb connections at most")
	tokensFile := fs.String("tokens-file", "", `bearer tokens: lines "<sha256 hex of a token> <admin|node:NAME>"`)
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
