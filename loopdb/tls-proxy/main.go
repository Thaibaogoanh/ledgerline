package main

import (
	"crypto/tls"
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"time"
)

const usage = `loopdb-tls: TLS for loopdb-server.

  loopdb-server --data ledger.db --auth-file users.auth --listen 127.0.0.1:5433
  loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert server.crt --key server.key
  psql "host=db.example port=5432 sslmode=verify-full sslrootcert=ca.crt user=app"

Refuses to start if the backend accepts logins without a password.
`

func main() {
	listen := flag.String("listen", "0.0.0.0:5432", "address clients connect to")
	backend := flag.String("backend", "127.0.0.1:5433", "loopdb-server address (keep it on loopback)")
	certFile := flag.String("cert", "", "PEM certificate chain (required)")
	keyFile := flag.String("key", "", "PEM private key (required)")
	maxConns := flag.Int("max-connections", 256, "concurrent client connections")
	handshake := flag.Duration("handshake-timeout", 10*time.Second, "time allowed from accept to an established TLS session")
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
	needsPassword, err := BackendRequiresPassword(*backend)
	if err != nil {
		logger.Fatalf("backend %s: %v", *backend, err)
	}
	if !needsPassword {
		logger.Fatalf("backend %s lets anyone in without a password (no --auth-file); "+
			"refusing to expose it to the network", *backend)
	}
	l, err := net.Listen("tcp", *listen)
	if err != nil {
		logger.Fatalf("listen: %v", err)
	}
	fmt.Printf("loopdb-tls listening on %s, backend %s\n", l.Addr(), *backend)
	p := &Proxy{
		Backend:          *backend,
		TLS:              Config(cert),
		HandshakeTimeout: *handshake,
		MaxConns:         *maxConns,
		Log:              logger,
	}
	logger.Fatal(p.Serve(l))
}
