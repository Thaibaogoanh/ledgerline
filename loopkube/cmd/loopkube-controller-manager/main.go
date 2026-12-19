// loopkube-controller-manager runs the control loops: ReplicaSet,
// StatefulSet, node lifecycle and garbage collection.
//
//	loopkube-controller-manager --api http://127.0.0.1:6443 \
//	    --token-file /etc/loopkube/controller-token \
//	    [--lease-grace 40s] [--evict-after 5m] [--resync 1s]
//
// The token is read from a file and must belong to the identity
// "controller": it may read nodes, pods, replica sets and stateful sets,
// create and delete pods, and write the status of nodes, replica sets and
// stateful sets. Run exactly one.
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
	"loopkube/internal/controller"
)

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	if err := run(os.Args[1:]); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintln(os.Stderr, "loopkube-controller-manager:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	fs := flag.NewFlagSet("loopkube-controller-manager", flag.ContinueOnError)
	apiURL := fs.String("api", "http://127.0.0.1:6443", "API server URL")
	tokenFile := fs.String("token-file", "", "file holding the controller's bearer token")
	grace := fs.Duration("lease-grace", 40*time.Second, "a node whose heartbeat is older becomes NotReady")
	evict := fs.Duration("evict-after", 5*time.Minute, "how long a node is NotReady before its pods are deleted")
	resync := fs.Duration("resync", time.Second, "longest time between rounds")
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
	if *evict < *grace {
		return errors.New("--evict-after shorter than --lease-grace would evict before a node is even NotReady for long")
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	m := controller.New(controller.Config{Client: client.New(*apiURL, token), LeaseGrace: *grace, EvictAfter: *evict, Resync: *resync})
	log.Printf("controller manager, API %s", *apiURL)
	return m.Run(ctx)
}
