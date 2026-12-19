// loopkube-agent runs on each node: it registers the node, renews its
// lease, and runs the pods bound to it with loopbox.
//
//	loopkube-agent --api https://127.0.0.1:6443 --ca /etc/loopkube/ca.pem \
//	    --token-file /etc/loopkube/token-node-node-1 \
//	    --node node-1 --loopbox /usr/local/bin/loopbox [--root DIR] [--store DIR] \
//	    [--net bridge] [--cpus 4] [--memory 8g] [--pids 4096] [--max-pods 110] [--label disk=ssd]... \
//	    [--volume-root /var/lib/loopkube/volumes] [--pod-root /run/loopkube/pods] \
//	    [--service-ip 10.88.0.1] [--service-proxy=true]
//
// With --service-proxy (the default) the agent also runs the node's
// service proxy: each Service on <service-ip>:<port>, forwarded to the
// Ready pods of this node (internal/proxy).
//
// The token is read from a file (never from the command line). It must
// belong to the identity node:<--node>: the API server lets it write only
// that Node and the status of pods bound to it.
//
// Needs root, because loopbox does. Killing the agent leaves the
// containers running; started again, it adopts them.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"loopkube/internal/agent"
	"loopkube/internal/api"
	"loopkube/internal/client"
	"loopkube/internal/proxy"
)

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	if err := run(); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintln(os.Stderr, "loopkube-agent:", err)
		os.Exit(1)
	}
}

func parseSize(s string) (int64, error) {
	mult := int64(1)
	switch {
	case strings.HasSuffix(s, "k"):
		mult, s = 1<<10, strings.TrimSuffix(s, "k")
	case strings.HasSuffix(s, "m"):
		mult, s = 1<<20, strings.TrimSuffix(s, "m")
	case strings.HasSuffix(s, "g"):
		mult, s = 1<<30, strings.TrimSuffix(s, "g")
	}
	n, err := strconv.ParseInt(s, 10, 64)
	if err != nil || n <= 0 {
		return 0, fmt.Errorf("bad size %q", s)
	}
	return n * mult, nil
}

// labelFlag collects --label KEY=VALUE; both parts are DNS labels.
type labelFlag map[string]string

func (l labelFlag) String() string { return fmt.Sprint(map[string]string(l)) }

func (l labelFlag) Set(s string) error {
	k, v, ok := strings.Cut(s, "=")
	if !ok || api.ValidNamespace(k) != nil || api.ValidNamespace(v) != nil {
		return fmt.Errorf("want KEY=VALUE, lowercase letters, digits and '-'")
	}
	if _, dup := l[k]; dup {
		return fmt.Errorf("label %s given twice", k)
	}
	l[k] = v
	return nil
}

func run() error {
	apiURL := flag.String("api", client.DefaultAPI, "API server URL")
	caFile := flag.String("ca", "", "the cluster's CA certificate (required for https)")
	tokenFile := flag.String("token-file", "", "file holding this node's bearer token")
	node := flag.String("node", "", "node name (the token must be node:<name>)")
	loopbox := flag.String("loopbox", "loopbox", "loopbox binary")
	root := flag.String("root", "", "loopbox --root (container state)")
	storeDir := flag.String("store", "", "loopbox --store (images)")
	netMode := flag.String("net", "bridge", "loopbox --net for pods: bridge or none")
	address := flag.String("address", "", "address other nodes reach this node at")
	cpus := flag.Float64("cpus", 1, "CPU capacity offered to pods, in cores")
	memory := flag.String("memory", "1g", "memory capacity offered to pods")
	maxPods := flag.Int64("max-pods", 110, "most pods on this node")
	pids := flag.Int64("pids", 4096, "processes and threads offered to pods (pods that set resources.pids count against it)")
	heartbeat := flag.Duration("heartbeat", 2*time.Second, "lease renewal period")
	resync := flag.Duration("resync", time.Second, "longest time between reconciles")
	backoffBase := flag.Duration("backoff-base", 10*time.Second, "first restart delay")
	backoffMax := flag.Duration("backoff-max", 5*time.Minute, "longest restart delay")
	volumeRoot := flag.String("volume-root", "/var/lib/loopkube/volumes", "where pod volumes live: DIR/<namespace>/<volume>")
	podRoot := flag.String("pod-root", "/run/loopkube/pods", "per-pod files (/etc/hosts, secrets); must be a tmpfs for secrets")
	serviceIP := flag.String("service-ip", "10.88.0.1", "where the service proxy listens and /etc/hosts points service names")
	serviceProxy := flag.Bool("service-proxy", true, "run the node's service proxy")
	labels := labelFlag{}
	flag.Var(labels, "label", "KEY=VALUE label of the Node, for nodeSelector (repeatable)")
	flag.Parse()

	if err := api.ValidName(*node); err != nil {
		return fmt.Errorf("--node: %v", err)
	}
	if *netMode != "bridge" && *netMode != "none" {
		return fmt.Errorf("--net must be bridge or none")
	}
	cl, err := client.Load(*apiURL, *tokenFile, *caFile)
	if err != nil {
		return err
	}
	mem, err := parseSize(*memory)
	if err != nil {
		return fmt.Errorf("--memory: %w", err)
	}

	if ip := net.ParseIP(*serviceIP); ip == nil || ip.To4() == nil {
		return fmt.Errorf("--service-ip must be an IPv4 address")
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if *serviceProxy {
		p := proxy.New(proxy.Config{Client: cl, Node: *node, ListenIP: *serviceIP, Resync: *resync})
		go p.Run(ctx)
	}
	a := agent.New(agent.Config{
		Node:        *node,
		Client:      cl,
		Runtime:     &agent.Loopbox{Binary: *loopbox, Root: *root, Store: *storeDir, Net: *netMode},
		Capacity:    api.Amounts{MilliCPU: int64(*cpus * 1000), MemoryBytes: mem, Pids: *pids},
		MaxPods:     *maxPods,
		Labels:      labels,
		VolumeRoot:  *volumeRoot,
		PodRoot:     *podRoot,
		ServiceIP:   *serviceIP,
		Address:     *address,
		Heartbeat:   *heartbeat,
		Resync:      *resync,
		BackoffBase: *backoffBase,
		BackoffMax:  *backoffMax,
	})
	log.Printf("agent for node %s, API %s", *node, *apiURL)
	return a.Run(ctx)
}
