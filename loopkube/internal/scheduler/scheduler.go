// Package scheduler places pending pods on nodes.
//
// One round: take the pods with no spec.nodeName, oldest first; for each,
// keep the nodes it fits (api.Fit: Ready, not cordoned, node selector,
// room for its requests, pod count) and whose lease is fresh; pick the
// least loaded; bind. A pod no node fits stays Pending, and its status
// says why, the way Kubernetes words it.
//
// The scheduler may be wrong: its copy of nodes and pods can be stale, and
// another scheduler may be binding at the same moment. The API server runs
// api.Fit again inside the bind transaction, so a wrong choice costs a
// 409 and a retry, never an overcommitted node or a pod bound twice.
package scheduler

import (
	"context"
	"errors"
	"log"
	"net/http"
	"sort"
	"sync/atomic"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

type Config struct {
	Client *client.Client
	// LeaseGrace: a node whose heartbeat is older than this gets no new
	// pods (default 40 s, Kubernetes' node-monitor-grace-period). Marking
	// it NotReady and moving its pods is the node lifecycle controller's
	// job (B4); the scheduler only stops adding to it.
	LeaseGrace time.Duration
	Resync     time.Duration // longest wait between rounds (default 1 s)
	Now        func() time.Time
	Log        *log.Logger
}

type Scheduler struct {
	cfg   Config
	nodes *client.Informer
	pods  *client.Informer

	// Binds counts binds that succeeded, Conflicts those the API server
	// refused with 409 (another scheduler was first, or the copy was
	// stale).
	Binds     atomic.Int64
	Conflicts atomic.Int64
}

var (
	podsRes, _  = api.ResourceByPlural("pods")
	nodesRes, _ = api.ResourceByPlural("nodes")
)

// ReasonUnschedulable is the pod status reason while no node fits.
const ReasonUnschedulable = "Unschedulable"

func New(cfg Config) *Scheduler {
	if cfg.LeaseGrace <= 0 {
		cfg.LeaseGrace = 40 * time.Second
	}
	if cfg.Resync <= 0 {
		cfg.Resync = time.Second
	}
	if cfg.Now == nil {
		cfg.Now = time.Now
	}
	if cfg.Log == nil {
		cfg.Log = log.Default()
	}
	return &Scheduler{
		cfg:   cfg,
		nodes: client.NewInformer(cfg.Client, nodesRes, ""),
		pods:  client.NewInformer(cfg.Client, podsRes, ""),
	}
}

// Run schedules until ctx ends. Losing the API server is not fatal.
func (s *Scheduler) Run(ctx context.Context) error {
	for ctx.Err() == nil {
		began := time.Now()
		_, err := s.nodes.Sync(ctx, 0)
		changed := false
		if err == nil {
			changed, err = s.pods.Sync(ctx, s.cfg.Resync)
		}
		if err != nil {
			if ctx.Err() != nil {
				break
			}
			s.cfg.Log.Printf("sync: %v", err)
			sleep(ctx, s.cfg.Resync)
			continue
		}
		if err := s.Round(ctx); err != nil && ctx.Err() == nil {
			s.cfg.Log.Printf("schedule: %v", err)
		}
		if !changed {
			// Node changes (a new node, a lease) do not wake the pod
			// watch: never wait longer than Resync, never spin faster.
			sleep(ctx, s.cfg.Resync-time.Since(began))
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

// Round tries once to place every pending pod.
func (s *Scheduler) Round(ctx context.Context) error {
	nodes := sortedObjects(s.nodes.Items(), func(a, b *api.Object) bool { return a.Metadata.Name < b.Metadata.Name })
	all := sortedObjects(s.pods.Items(), olderFirst)
	index := map[string]int{}
	for i, p := range all {
		index[p.Metadata.Namespace+"/"+p.Metadata.Name] = i
	}
	for _, pod := range all {
		spec, err := api.Decode[api.PodSpec](pod.Spec)
		if err != nil || spec.NodeName != "" {
			continue
		}
		st, _ := api.Decode[api.PodStatus](pod.Status)
		if st.Phase == api.PodSucceeded || st.Phase == api.PodFailed {
			continue
		}
		node, why := s.choose(nodes, all, &spec)
		if node == "" {
			if err := s.unschedulable(ctx, pod, st, why); err != nil {
				return err
			}
			continue
		}
		out, err := s.cfg.Client.Bind(ctx, pod.Metadata.Namespace, pod.Metadata.Name, node)
		switch {
		case err == nil:
			s.Binds.Add(1)
			s.pods.Put(out)
			// Later pods of this round count this one.
			all[index[out.Metadata.Namespace+"/"+out.Metadata.Name]] = out
		case client.Code(err) == http.StatusConflict:
			s.Conflicts.Add(1)
			s.cfg.Log.Printf("bind %s/%s to %s: %v", pod.Metadata.Namespace, pod.Metadata.Name, node, err)
		case client.Code(err) == http.StatusNotFound:
			// Deleted meanwhile.
		default:
			return err
		}
	}
	return nil
}

// choose returns the best node for the pod, or "" and why none fits.
func (s *Scheduler) choose(nodes, pods []*api.Object, spec *api.PodSpec) (string, string) {
	best, bestScore := "", 0.0
	reasons := map[string]int{}
	now := s.cfg.Now()
	for _, n := range nodes {
		if !s.leaseFresh(n, now) {
			reasons[api.ReasonLease]++
			continue
		}
		used, err := api.Fit(n, pods, spec)
		if err != nil {
			var m *api.Misfit
			if errors.As(err, &m) {
				reasons[m.Reason]++
			} else {
				reasons["unreadable"]++
			}
			continue
		}
		st, _ := api.Decode[api.NodeStatus](n.Status)
		score := load(used, spec.Resources, st)
		// Nodes are in name order: ties go to the first, so the choice
		// is the same every time.
		if best == "" || score < bestScore {
			best, bestScore = n.Metadata.Name, score
		}
	}
	if best == "" {
		return "", api.Summarize(len(nodes), reasons)
	}
	return best, ""
}

// load is how full a node would be with the pod on it: the mean of the
// fractions of CPU and memory requested, the resources the node reports
// (Kubernetes' LeastAllocated, inverted). Lower is better. A node
// reporting neither is scored by its pod count.
func load(used api.Usage, want api.Amounts, st api.NodeStatus) float64 {
	var sum float64
	var terms int
	if c := st.Capacity.MilliCPU; c > 0 {
		sum += float64(used.MilliCPU+want.MilliCPU) / float64(c)
		terms++
	}
	if c := st.Capacity.MemoryBytes; c > 0 {
		sum += float64(used.MemoryBytes+want.MemoryBytes) / float64(c)
		terms++
	}
	if terms == 0 {
		return float64(used.Pods + 1)
	}
	return sum / float64(terms)
}

func (s *Scheduler) leaseFresh(n *api.Object, now time.Time) bool {
	st, err := api.Decode[api.NodeStatus](n.Status)
	if err != nil {
		return false
	}
	beat, err := time.Parse(time.RFC3339Nano, st.HeartbeatTime)
	return err == nil && now.Sub(beat) <= s.cfg.LeaseGrace
}

// unschedulable records why the pod waits, once per change of reason.
func (s *Scheduler) unschedulable(ctx context.Context, pod *api.Object, st api.PodStatus, why string) error {
	if st.Phase == api.PodPending && st.Reason == ReasonUnschedulable && st.Message == why {
		return nil
	}
	st.Phase, st.Reason, st.Message = api.PodPending, ReasonUnschedulable, why
	next := *pod
	next.Status = api.Encode(st)
	out, err := s.cfg.Client.UpdateStatus(ctx, podsRes, &next)
	switch {
	case err == nil:
		s.pods.Put(out)
		return nil
	case client.Code(err) == http.StatusConflict, client.Code(err) == http.StatusNotFound,
		client.Code(err) == http.StatusForbidden: // bound by someone else meanwhile
		return nil
	}
	return err
}

func olderFirst(a, b *api.Object) bool {
	if a.Metadata.CreationTimestamp != b.Metadata.CreationTimestamp {
		return a.Metadata.CreationTimestamp < b.Metadata.CreationTimestamp
	}
	if a.Metadata.Namespace != b.Metadata.Namespace {
		return a.Metadata.Namespace < b.Metadata.Namespace
	}
	return a.Metadata.Name < b.Metadata.Name
}

func sortedObjects(m map[string]*api.Object, less func(a, b *api.Object) bool) []*api.Object {
	out := make([]*api.Object, 0, len(m))
	for _, o := range m {
		out = append(out, o)
	}
	sort.Slice(out, func(i, j int) bool { return less(out[i], out[j]) })
	return out
}
