// Package proxy is the node's service proxy: for every Service it listens
// on <ListenIP>:<port> and forwards each TCP connection to one of the
// service's endpoints, in turn. It is the userspace mode of the first
// kube-proxy: simple and easy to observe, at the cost of copying every
// byte through this process (kube-proxy now programs iptables or IPVS so
// the kernel forwards instead).
//
// Only endpoints on this node are used. Every node's loopbox puts its pods
// in the same subnet (10.88.0.0/16) with no routes between nodes, so a pod
// on another node is not reachable from here; Kubernetes solves that with
// a CNI plugin giving each node its own pod range and routes. Until then a
// service is served by the Ready pods on the caller's node.
package proxy

import (
	"context"
	"errors"
	"io"
	"log"
	"net"
	"sort"
	"strconv"
	"sync"
	"sync/atomic"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

type Config struct {
	Client *client.Client
	// Node: only endpoints on this node are used (see the package doc).
	Node string
	// ListenIP is the service IP: the bridge's gateway (10.88.0.1), which
	// every pod on the node can reach and nothing outside the node can.
	ListenIP    string
	Resync      time.Duration // longest wait between rounds (default 1 s)
	DialTimeout time.Duration // per endpoint (default 2 s)
	Log         *log.Logger
}

type Proxy struct {
	cfg       Config
	svcs, eps *client.Informer

	mu        sync.Mutex
	listeners map[int]*listener // by port
	failed    map[int]string    // last listen error, logged once

	// Forwarded counts connections sent to an endpoint (tests, metrics).
	Forwarded atomic.Int64
}

type listener struct {
	service  string // namespace/name
	ln       net.Listener
	backends atomic.Pointer[[]string] // ip:port, in endpoints order
	next     atomic.Uint64
}

var (
	svcRes, _ = api.ResourceByPlural("services")
	epRes, _  = api.ResourceByPlural("endpoints")
)

func New(cfg Config) *Proxy {
	if cfg.ListenIP == "" {
		cfg.ListenIP = "10.88.0.1"
	}
	if cfg.Resync <= 0 {
		cfg.Resync = time.Second
	}
	if cfg.DialTimeout <= 0 {
		cfg.DialTimeout = 2 * time.Second
	}
	if cfg.Log == nil {
		cfg.Log = log.Default()
	}
	return &Proxy{
		cfg:       cfg,
		svcs:      client.NewInformer(cfg.Client, svcRes, ""),
		eps:       client.NewInformer(cfg.Client, epRes, ""),
		listeners: map[int]*listener{},
		failed:    map[int]string{},
	}
}

// Run serves until ctx ends, then closes every listener. Connections in
// flight are left to finish.
func (p *Proxy) Run(ctx context.Context) error {
	defer p.closeAll()
	for ctx.Err() == nil {
		began := time.Now()
		_, err := p.svcs.Sync(ctx, 0)
		var changed bool
		if err == nil {
			// Endpoints change most (every readiness flip): wait on them.
			changed, err = p.eps.Sync(ctx, p.cfg.Resync)
		}
		if err != nil {
			if ctx.Err() != nil {
				break
			}
			p.cfg.Log.Printf("proxy sync: %v", err)
			sleep(ctx, p.cfg.Resync)
			continue
		}
		p.Apply()
		if !changed {
			sleep(ctx, p.cfg.Resync-time.Since(began))
		}
	}
	return ctx.Err()
}

func sleep(ctx context.Context, d time.Duration) {
	if d <= 0 {
		return
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
	case <-t.C:
	}
}

// Apply makes the listeners and their endpoints match the copies.
func (p *Proxy) Apply() {
	type want struct {
		service  string
		backends []string
	}
	wanted := map[int]want{}
	eps := p.eps.Items()
	for key, svc := range p.svcs.Items() {
		spec, err := api.Decode[api.ServiceSpec](svc.Spec)
		if err != nil || spec.Validate() != nil {
			continue
		}
		var backends []string
		if ep, ok := eps[key]; ok && owned(ep, svc) {
			list, _ := api.Decode[api.EndpointsSpec](ep.Spec)
			for _, a := range list.Addresses {
				if a.Node == p.cfg.Node {
					backends = append(backends, net.JoinHostPort(a.IP, strconv.Itoa(a.Port)))
				}
			}
		}
		wanted[spec.Port] = want{key, backends}
	}

	p.mu.Lock()
	defer p.mu.Unlock()
	for port, l := range p.listeners {
		if w, ok := wanted[port]; !ok || w.service != l.service {
			l.ln.Close() // a removed service, or the port changed hands
			delete(p.listeners, port)
			p.cfg.Log.Printf("proxy: stopped %s on port %d", l.service, port)
		}
	}
	ports := make([]int, 0, len(wanted))
	for port := range wanted {
		ports = append(ports, port)
	}
	sort.Ints(ports)
	for _, port := range ports {
		w := wanted[port]
		l, ok := p.listeners[port]
		if !ok {
			ln, err := net.Listen("tcp", net.JoinHostPort(p.cfg.ListenIP, strconv.Itoa(port)))
			if err != nil {
				// The bridge may not exist yet (loopbox makes it with the
				// first pod): try again next round, log once.
				if p.failed[port] != err.Error() {
					p.failed[port] = err.Error()
					p.cfg.Log.Printf("proxy: %s on port %d: %v", w.service, port, err)
				}
				continue
			}
			delete(p.failed, port)
			l = &listener{service: w.service, ln: ln}
			l.backends.Store(&w.backends) // before the first Accept
			p.listeners[port] = l
			go p.serve(l)
			p.cfg.Log.Printf("proxy: serving %s on %s", w.service, ln.Addr())
		}
		backends := w.backends
		l.backends.Store(&backends)
	}
}

// owned: endpoints left by an older service of the same name do not count.
func owned(ep, svc *api.Object) bool {
	for _, r := range ep.Metadata.OwnerReferences {
		if r.Controller && r.UID == svc.Metadata.UID {
			return true
		}
	}
	return false
}

func (p *Proxy) closeAll() {
	p.mu.Lock()
	defer p.mu.Unlock()
	for port, l := range p.listeners {
		l.ln.Close()
		delete(p.listeners, port)
	}
}

func (p *Proxy) serve(l *listener) {
	for {
		conn, err := l.ln.Accept()
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}
			time.Sleep(10 * time.Millisecond) // e.g. out of file descriptors
			continue
		}
		go p.forward(l, conn)
	}
}

// forward sends one connection to the next endpoint that answers. With no
// endpoint (nothing Ready on this node) the connection is closed at once:
// the caller sees a refusal, not a hang.
func (p *Proxy) forward(l *listener, in net.Conn) {
	defer in.Close()
	backends := *l.backends.Load()
	start := l.next.Add(1)
	for i := range backends {
		addr := backends[(int(start)+i)%len(backends)]
		out, err := net.DialTimeout("tcp", addr, p.cfg.DialTimeout)
		if err != nil {
			continue // the next one; the endpoints list will catch up
		}
		p.Forwarded.Add(1)
		splice(in, out)
		return
	}
}

// splice copies both ways until both sides are done, passing on a
// half-close so request/response protocols that close their write side
// still get their answer.
func splice(a, b net.Conn) {
	defer b.Close()
	var wg sync.WaitGroup
	wg.Add(2)
	pipe := func(dst, src net.Conn) {
		defer wg.Done()
		io.Copy(dst, src)
		if tcp, ok := dst.(*net.TCPConn); ok {
			tcp.CloseWrite()
		} else {
			dst.Close()
		}
	}
	go pipe(a, b)
	go pipe(b, a)
	wg.Wait()
}
