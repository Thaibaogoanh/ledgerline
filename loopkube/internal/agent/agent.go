// Package agent is loopkube's node agent (the kubelet's job): it registers
// its Node, renews the node's lease, and makes the containers on this node
// match the pods bound to it.
//
// The agent keeps no state of its own that matters. What should run comes
// from the API server; what does run comes from the runtime, looked up by
// container names derived from pod uids. So an agent killed with -9 and
// started again finds the same containers still running, adopts them, and
// starts nothing twice. The few counters that must survive it (restart
// count, when the next restart is due) live in the pod's status.
package agent

import (
	"context"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

type Config struct {
	Node     string
	Client   *client.Client
	Runtime  Runtime
	Capacity api.Amounts
	MaxPods  int64
	Address  string
	// Labels are set when the agent creates its Node (pods select nodes
	// by them). On an existing Node they are the admin's to change.
	Labels map[string]string
	// VolumeRoot holds pod volumes: <VolumeRoot>/<namespace>/<name>
	// (default /var/lib/loopkube/volumes). Deleting a pod keeps its data.
	VolumeRoot string
	// PodRoot holds each pod's /etc/hosts and secret volumes:
	// <PodRoot>/<container id>/ (default /run/loopkube/pods, a tmpfs).
	PodRoot string
	// PodRootCheck vets PodRoot before a secret is written there (default
	// RequireTmpfs).
	PodRootCheck func(dir string) error
	// ServiceIP is where this node's proxy serves the services; the pods'
	// /etc/hosts maps every service name to it (default 10.88.0.1, the
	// loopbox bridge's gateway).
	ServiceIP string

	Heartbeat time.Duration // lease renewal (default 2 s)
	Resync    time.Duration // longest wait between reconciles (default 1 s)

	// Restart backoff after a container exits: BackoffBase doubled each
	// time, at most BackoffMax; a container that ran BackoffReset without
	// exiting starts over from BackoffBase. Kubernetes: 10 s, 5 min, 10 min.
	BackoffBase  time.Duration
	BackoffMax   time.Duration
	BackoffReset time.Duration

	// ProbeUnit is what one "second" in a probe spec means (default 1 s;
	// tests shrink it).
	ProbeUnit time.Duration

	Now func() time.Time
	Log *log.Logger
}

func (c *Config) defaults() {
	set := func(d *time.Duration, v time.Duration) {
		if *d <= 0 {
			*d = v
		}
	}
	set(&c.Heartbeat, 2*time.Second)
	set(&c.Resync, time.Second)
	set(&c.BackoffBase, 10*time.Second)
	set(&c.BackoffMax, 5*time.Minute)
	set(&c.BackoffReset, 10*time.Minute)
	set(&c.ProbeUnit, time.Second)
	if c.Now == nil {
		c.Now = time.Now
	}
	if c.Log == nil {
		c.Log = log.Default()
	}
	if c.VolumeRoot == "" {
		c.VolumeRoot = "/var/lib/loopkube/volumes"
	}
	if c.PodRoot == "" {
		c.PodRoot = "/run/loopkube/pods"
	}
	if c.PodRootCheck == nil {
		c.PodRootCheck = RequireTmpfs
	}
	if c.ServiceIP == "" {
		c.ServiceIP = "10.88.0.1"
	}
}

type Agent struct {
	cfg   Config
	pods  *client.Informer
	svcs  *client.Informer     // for /etc/hosts
	state map[string]*podState // by pod uid
	// holdVolumes: a container whose pod is gone could not be removed in
	// this reconcile, so no pod with volumes starts: the old container
	// might still be writing to the same data.
	holdVolumes bool
}

// podState is what the agent tracks about one pod between reconciles.
type podState struct {
	restarts  int       // reported as restartCount
	crashes   int       // consecutive short runs: the backoff exponent
	nextStart time.Time // zero: start as soon as there is no container
	lastExit  *int
	lastEnd   time.Time
	done      bool   // finished for good (Never, or OnFailure with exit 0)
	phase     string // when done
	reason    string // why the last run ended, or why it is waiting

	containerStarted time.Time // of the current container, by our clock
	live, ready      probeState
}

var (
	podsRes, _  = api.ResourceByPlural("pods")
	nodesRes, _ = api.ResourceByPlural("nodes")
	svcRes, _   = api.ResourceByPlural("services")
)

func New(cfg Config) *Agent {
	cfg.defaults()
	return &Agent{cfg: cfg, pods: client.NewInformer(cfg.Client, podsRes, ""),
		svcs: client.NewInformer(cfg.Client, svcRes, ""), state: map[string]*podState{}}
}

// Run works until ctx ends. Losing the API server is not fatal: the agent
// keeps the containers as they are and tries again.
func (a *Agent) Run(ctx context.Context) error {
	lock, err := LockPodRoot(a.cfg.PodRoot)
	if err != nil {
		return err
	}
	defer lock.Close()
	for {
		if err := a.register(ctx); err == nil {
			break
		} else if ctx.Err() != nil {
			return ctx.Err()
		} else {
			a.cfg.Log.Printf("register node %s: %v", a.cfg.Node, err)
		}
		sleep(ctx, a.cfg.Resync)
	}
	go a.heartbeats(ctx)
	for ctx.Err() == nil {
		began := time.Now()
		_, err := a.svcs.Sync(ctx, 0)
		changed := false
		if err == nil {
			changed, err = a.pods.Sync(ctx, a.cfg.Resync)
		}
		if err == nil && !changed {
			// The watch waits in whole seconds; never spin faster than
			// Resync when nothing happens.
			sleep(ctx, a.cfg.Resync-time.Since(began))
		}
		if err != nil {
			if ctx.Err() != nil {
				break
			}
			a.cfg.Log.Printf("sync: %v", err)
			sleep(ctx, a.cfg.Resync)
			continue
		}
		if err := a.Reconcile(ctx); err != nil && ctx.Err() == nil {
			a.cfg.Log.Printf("reconcile: %v", err)
		}
	}
	return ctx.Err()
}

func sleep(ctx context.Context, d time.Duration) {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
	case <-t.C:
	}
}

func (a *Agent) nodeStatus() api.NodeStatus {
	return api.NodeStatus{
		Capacity:      a.cfg.Capacity,
		MaxPods:       a.cfg.MaxPods,
		HeartbeatTime: a.cfg.Now().UTC().Format(time.RFC3339Nano),
		Ready:         true,
		Address:       a.cfg.Address,
		AgentVersion:  "loopkube-agent/b2",
	}
}

// register creates the Node, or takes over an existing one (the agent
// restarted).
func (a *Agent) register(ctx context.Context) error {
	node := &api.Object{Metadata: api.Meta{Name: a.cfg.Node, Labels: a.cfg.Labels}, Spec: api.Encode(api.NodeSpec{})}
	if _, err := a.cfg.Client.Create(ctx, nodesRes, "", node); err != nil && client.Code(err) != http.StatusConflict {
		return err
	}
	return a.renew(ctx)
}

// renew writes the lease: the node's status with a fresh heartbeat.
func (a *Agent) renew(ctx context.Context) error {
	node, err := a.cfg.Client.Get(ctx, nodesRes, "", a.cfg.Node)
	if err != nil {
		return err
	}
	node.Status = api.Encode(a.nodeStatus())
	_, err = a.cfg.Client.UpdateStatus(ctx, nodesRes, node)
	return err
}

func (a *Agent) heartbeats(ctx context.Context) {
	t := time.NewTicker(a.cfg.Heartbeat)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			if err := a.renew(ctx); err != nil && ctx.Err() == nil {
				a.cfg.Log.Printf("renew lease: %v", err)
			}
		}
	}
}

// volumes makes sure each volume's directory exists and resolves it.
// Names are DNS labels (validated by the API server), so the path cannot
// leave VolumeRoot.
func (a *Agent) volumes(namespace string, vs []api.PodVolume) ([]Mount, error) {
	var mounts []Mount
	for _, v := range vs {
		if api.ValidNamespace(namespace) != nil || api.ValidNamespace(v.Name) != nil {
			return nil, fmt.Errorf("volume %q in namespace %q: bad name", v.Name, namespace)
		}
		dir := filepath.Join(a.cfg.VolumeRoot, namespace, v.Name)
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return nil, fmt.Errorf("volume %s: %w", v.Name, err)
		}
		mounts = append(mounts, Mount{Host: dir, Path: v.MountPath, ReadOnly: v.ReadOnly})
	}
	return mounts, nil
}

func (a *Agent) backoff(crashes int) time.Duration {
	d := a.cfg.BackoffBase
	for i := 1; i < crashes && d < a.cfg.BackoffMax; i++ {
		d *= 2
	}
	return min(d, a.cfg.BackoffMax)
}

// adopt builds the state of a pod first seen by this agent process from
// what the pod's status says: after a restart of the agent, the restart
// count and a pending backoff carry on.
func adopt(st api.PodStatus) *podState {
	ps := &podState{restarts: st.RestartCount, crashes: st.RestartCount, lastExit: st.LastExitCode}
	if t, err := time.Parse(time.RFC3339Nano, st.NextRestartAt); err == nil {
		ps.nextStart = t
	}
	if st.Phase == api.PodSucceeded || st.Phase == api.PodFailed {
		ps.done, ps.phase, ps.reason = true, st.Phase, st.Reason
	}
	return ps
}

// Reconcile makes the runtime match the pods bound to this node, once.
func (a *Agent) Reconcile(ctx context.Context) error {
	containers, err := a.cfg.Runtime.List(ctx)
	if err != nil {
		return fmt.Errorf("list containers: %w", err)
	}
	running := map[string]Container{}
	for _, c := range containers {
		running[c.ID] = c
	}

	mine := map[string]*api.Object{} // container id -> pod
	for _, pod := range a.pods.Items() {
		spec, err := api.Decode[api.PodSpec](pod.Spec)
		if err != nil || spec.NodeName != a.cfg.Node {
			continue
		}
		mine[ContainerID(pod.Metadata.UID)] = pod
	}

	// Containers whose pod is gone, or now bound elsewhere: remove.
	var errs []error
	a.holdVolumes = false
	for id := range running {
		if _, ok := mine[id]; !ok {
			if err := a.cfg.Runtime.Remove(ctx, id); err != nil {
				errs = append(errs, err)
				a.holdVolumes = true
				continue
			}
			a.cfg.Log.Printf("removed container %s: its pod is gone", id)
		}
	}
	for uid := range a.state {
		if _, ok := mine[ContainerID(uid)]; !ok {
			delete(a.state, uid)
		}
	}
	// Directories of containers that are gone; a container that could not
	// be removed keeps its own.
	keep := map[string]bool{}
	for id := range running {
		keep[id] = true
	}
	for id := range mine {
		keep[id] = true
	}
	if err := a.sweepPodDirs(keep); err != nil {
		errs = append(errs, err)
	}
	if err := a.refreshHosts(mine, running); err != nil {
		errs = append(errs, err)
	}

	ids := make([]string, 0, len(mine))
	for id := range mine {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		c, exists := running[id]
		var cp *Container
		if exists {
			cp = &c
		}
		if err := a.syncPod(ctx, mine[id], cp); err != nil {
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}

func (a *Agent) syncPod(ctx context.Context, pod *api.Object, c *Container) error {
	spec, _ := api.Decode[api.PodSpec](pod.Spec)
	status, _ := api.Decode[api.PodStatus](pod.Status)
	uid := pod.Metadata.UID
	id := ContainerID(uid)
	st, ok := a.state[uid]
	if !ok {
		st = adopt(status)
		a.state[uid] = st
		if c != nil && c.Running {
			a.cfg.Log.Printf("adopted running container %s of pod %s/%s", id, pod.Metadata.Namespace, pod.Metadata.Name)
			// Keep the start time this agent (or its predecessor) reported.
			st.containerStarted = c.StartedAt
			if t, err := time.Parse(time.RFC3339Nano, status.StartedAt); err == nil {
				st.containerStarted = t
			}
			if st.containerStarted.IsZero() {
				st.containerStarted = a.cfg.Now()
			}
		}
	}
	now := a.cfg.Now()
	runningNow, ip := c != nil && c.Running, ""
	if c != nil {
		ip = c.IP
	}

	switch {
	case st.done:
		// Finished for good; the stopped container stays (like
		// Kubernetes) until the pod is deleted.

	case c != nil && c.Running:
		if a.probe(ctx, id, c, &spec, st, now) {
			// Liveness failed: kill it, then treat it like an exit.
			if err := a.cfg.Runtime.Remove(ctx, id); err != nil {
				return err
			}
			a.exited(st, &spec, 137, false, now, "LivenessProbeFailed")
			runningNow = false
		}

	case c != nil && c.Exited:
		reason := "Error"
		if c.ExitCode == 0 {
			reason = "Completed"
		}
		if c.OOMKilled {
			reason = "OOMKilled"
		}
		a.exited(st, &spec, c.ExitCode, c.OOMKilled, now, reason)
		if !st.done {
			if err := a.cfg.Runtime.Remove(ctx, id); err != nil {
				return err
			}
		}

	case c != nil:
		// Created but not started (an agent died between create and
		// start): start over.
		if err := a.cfg.Runtime.Remove(ctx, id); err != nil {
			return err
		}

	default: // no container
		if now.Before(st.nextStart) {
			break // backing off
		}
		if a.holdVolumes && len(spec.Volumes) > 0 {
			break // see holdVolumes
		}
		mounts, err := a.mounts(ctx, pod, &spec)
		if err == nil {
			err = a.cfg.Runtime.Start(ctx, id, &spec, StartOptions{Hostname: PodHostname(pod.Metadata.Name), Mounts: mounts})
		}
		if err != nil {
			a.cfg.Log.Printf("start %s: %v", id, err)
			a.exited(st, &spec, -1, false, now, "StartError")
			st.reason = "StartError: " + err.Error()
		} else {
			st.containerStarted = now
			st.live, st.ready = probeState{}, probeState{}
			st.nextStart = time.Time{}
			runningNow = true // its IP shows on the next reconcile
			a.cfg.Log.Printf("started container %s for pod %s/%s", id, pod.Metadata.Namespace, pod.Metadata.Name)
		}
	}

	return a.report(ctx, pod, a.status(st, runningNow, ip, &spec))
}

// exited records the end of a run and decides what comes next.
func (a *Agent) exited(st *podState, spec *api.PodSpec, code int, oom bool, now time.Time, reason string) {
	st.lastExit = &code
	st.lastEnd = now
	st.reason = reason
	policy := spec.Policy()
	if policy == "Never" || (policy == "OnFailure" && code == 0) {
		st.done = true
		st.phase = api.PodFailed
		if code == 0 {
			st.phase = api.PodSucceeded
		}
		return
	}
	// A run that lasted BackoffReset was not a crash loop: start over.
	if !st.containerStarted.IsZero() && now.Sub(st.containerStarted) >= a.cfg.BackoffReset {
		st.crashes = 0
	}
	st.crashes++
	st.restarts++
	st.nextStart = now.Add(a.backoff(st.crashes))
	st.containerStarted = time.Time{}
}

func (a *Agent) status(st *podState, running bool, ip string, spec *api.PodSpec) api.PodStatus {
	s := api.PodStatus{RestartCount: st.restarts, LastExitCode: st.lastExit}
	if !st.lastEnd.IsZero() {
		s.LastFinished = st.lastEnd.UTC().Format(time.RFC3339Nano)
	}
	switch {
	case st.done:
		s.Phase, s.Reason = st.phase, st.reason
	case running:
		s.Phase = api.PodRunning
		s.PodIP = ip
		s.StartedAt = st.containerStarted.UTC().Format(time.RFC3339Nano)
		s.Ready = spec.ReadinessProbe == nil || st.ready.ok
	case !st.nextStart.IsZero():
		s.Phase = api.PodRunning // as Kubernetes: the pod runs, its container waits
		if st.restarts == 0 {
			s.Phase = api.PodPending
		}
		s.Reason = "CrashLoopBackOff"
		s.Message = "last run: " + st.reason
		s.NextRestartAt = st.nextStart.UTC().Format(time.RFC3339Nano)
	default:
		s.Phase = api.PodPending
		s.Reason = st.reason
	}
	return s
}

// report writes the pod's status if it changed. A 409 means someone else
// wrote the pod meanwhile: the next reconcile, with the fresh copy, tries
// again.
func (a *Agent) report(ctx context.Context, pod *api.Object, s api.PodStatus) error {
	next := api.Encode(s)
	if api.SameJSON(pod.Status, next) {
		return nil
	}
	upd := *pod
	upd.Status = next
	out, err := a.cfg.Client.UpdateStatus(ctx, podsRes, &upd)
	switch {
	case err == nil:
		a.pods.Put(out)
		return nil
	case client.Code(err) == http.StatusConflict || client.Code(err) == http.StatusNotFound:
		return nil
	default:
		return fmt.Errorf("report status of %s/%s: %w", pod.Metadata.Namespace, pod.Metadata.Name, err)
	}
}

// ParseRV is a helper for tests and logs.
func ParseRV(o *api.Object) int64 {
	n, _ := strconv.ParseInt(o.Metadata.ResourceVersion, 10, 64)
	return n
}
