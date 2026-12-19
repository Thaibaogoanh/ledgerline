package main

import (
	"crypto/tls"
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"os/signal"
	"runtime"
	"syscall"
	"time"
)

const usage = `loopdb-tls: TLS for loopdb-server.

  loopdb-server --data ledger.db --auth-file users.auth --listen 127.0.0.1:5433
  loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert server.crt --key server.key
  psql "host=db.example port=5432 sslmode=verify-full sslrootcert=ca.crt user=app"

  # Or both in one container, loopdb-server started (and stopped) by loopdb-tls:
  loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert server.crt --key server.key -- \
      loopdb-server --data ledger.db --auth-file users.auth --listen 127.0.0.1:5433

Refuses to start if the backend accepts logins without a password.
`

func main() {
	listen := flag.String("listen", "0.0.0.0:5432", "address clients connect to")
	backend := flag.String("backend", "127.0.0.1:5433", "loopdb-server address (keep it on loopback)")
	certFile := flag.String("cert", "", "PEM certificate chain (required)")
	keyFile := flag.String("key", "", "PEM private key (required)")
	maxConns := flag.Int("max-connections", 256, "concurrent client connections")
	handshake := flag.Duration("handshake-timeout", 10*time.Second, "time allowed from accept to an established TLS session")
	backendWait := flag.Duration("backend-wait", 30*time.Second, "with a command after --: how long it may take to answer")
	flag.Usage = func() {
		fmt.Fprint(os.Stderr, usage)
		flag.PrintDefaults()
	}
	flag.Parse()
	logger := log.New(os.Stderr, "loopdb-tls: ", log.LstdFlags)
	if *certFile == "" || *keyFile == "" {
		flag.Usage()
		os.Exit(2)
	}
	cert, err := tls.LoadX509KeyPair(*certFile, *keyFile)
	if err != nil {
		logger.Fatalf("certificate: %v", err)
	}
	var child *Child
	if flag.NArg() > 0 {
		// PR_SET_PDEATHSIG fires when the forking *thread* exits, not the
		// process. Fork from the main thread, locked to this goroutine,
		// which lives until the process exits: Go may otherwise retire
		// the thread and kill loopdb with it.
		runtime.LockOSThread()
		if child, err = StartChild(flag.Args()); err != nil {
			logger.Fatalf("backend command: %v", err)
		}
	}
	// From here on, every way out stops the child first.
	fail := func(format string, a ...any) {
		logger.Printf(format, a...)
		if child != nil {
			child.Stop(10 * time.Second)
		}
		os.Exit(1)
	}
	needsPassword, err := WaitBackend(*backend, child, *backendWait)
	if err != nil {
		fail("backend %s: %v", *backend, err)
	}
	if !needsPassword {
		fail("backend %s lets anyone in without a password (no --auth-file); "+
			"refusing to expose it to the network", *backend)
	}
	l, err := net.Listen("tcp", *listen)
	if err != nil {
		fail("listen: %v", err)
	}
	fmt.Printf("loopdb-tls listening on %s, backend %s\n", l.Addr(), *backend)
	p := &Proxy{
		Backend:          *backend,
		TLS:              Config(cert),
		HandshakeTimeout: *handshake,
		MaxConns:         *maxConns,
		Log:              logger,
	}
	if child == nil {
		logger.Fatal(p.Serve(l))
	}
	served := make(chan error, 1)
	go func() { served <- p.Serve(l) }()
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGTERM, os.Interrupt)
	select {
	case <-child.Done():
		logger.Printf("backend command %s: exiting", child)
		os.Exit(child.ExitCode())
	case err := <-served:
		fail("serve: %v", err)
	case sig := <-signals:
		logger.Printf("%v: stopping the backend", sig)
		child.Stop(10 * time.Second)
		os.Exit(0)
	}
}
