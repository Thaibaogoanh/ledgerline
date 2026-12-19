// loopkube-scheduler places pending pods on nodes.
//
//	loopkube-scheduler --api http://127.0.0.1:6443 --token-file /etc/loopkube/scheduler-token \
//	    [--lease-grace 40s] [--resync 1s]
//
// The token is read from a file (never from the command line) and must
// belong to the identity "scheduler": the API server lets it read nodes
// and pods, bind pods, and write the status of pods not bound yet.
//
// Running two is safe (the API server checks every bind in the write
// transaction) but wasteful: they race for the same pods. One is enough;
// a restarted scheduler simply starts over from a fresh list.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"loopkube/internal/client"
	"loopkube/internal/scheduler"
)

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	if err := run(os.Args[1:]); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintln(os.Stderr, "loopkube-scheduler:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	fs := flag.NewFlagSet("loopkube-scheduler", flag.ContinueOnError)
	apiURL := fs.String("api", "http://127.0.0.1:6443", "API server URL")
	tokenFile := fs.String("token-file", "", "file holding the scheduler's bearer token")
	grace := fs.Duration("lease-grace", 40*time.Second, "a node whose heartbeat is older gets no new pods")
	resync := fs.Duration("resync", time.Second, "longest time between scheduling rounds")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if *tokenFile == "" {
		return errors.New("--token-file is required")
	}
	raw, err := os.ReadFile(*tokenFile)
	if err != nil {
		return fmt.Errorf("--token-file: %w", err)
	}
	token := strings.TrimSpace(string(raw))
	if token == "" {
		return errors.New("the token file is empty")
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	s := scheduler.New(scheduler.Config{Client: client.New(*apiURL, token), LeaseGrace: *grace, Resync: *resync})
	log.Printf("scheduler, API %s", *apiURL)
	return s.Run(ctx)
}
