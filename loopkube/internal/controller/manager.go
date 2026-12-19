// Package controller runs loopkube's control loops in one process:
//
//   - ReplicaSet: keeps `replicas` pods of a template running.
//   - StatefulSet: pods with fixed names <set>-0, <set>-1..., created in
//     order, each with its own volume, and pinned to the node its volume
//     lives on.
//   - Node lifecycle: a node whose lease expired becomes NotReady; after
//     EvictAfter its pods are deleted so their controllers replace them
//     elsewhere, except stateful set pods (see statefulset.go).
//   - Garbage collection: pods whose owner is gone are deleted.
//
// Like every loopkube component it works from informer copies, which can
// be stale. Creating too much is repaired by the next round; deleting by
// mistake is not, so every delete is confirmed first: an owner is re-read
// before its pods count as orphans, a node before its pods are evicted,
// and each delete carries the pod's resourceVersion, so a pod replaced
// under the same name is never the one deleted.
//
// Run one controller manager. Two would both create pods for the same
// replica set (Kubernetes runs one, with leader election).
package controller

import (
	"context"
	"crypto/rand"
	"errors"
	"log"
	"net/http"
	"sort"
	"strconv"
	"sync/atomic"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

type Config struct {
	Client *client.Client
	Resync time.Duration // longest wait between rounds (default 1 s)
	// LeaseGrace: a heartbeat older than this makes the node NotReady
	// (default 40 s, Kubernetes' node-monitor-grace-period).
	LeaseGrace time.Duration
	// EvictAfter: how long a node stays NotReady before its pods are
	// deleted (default 5 min, Kubernetes' default eviction timeout).
	EvictAfter time.Duration
	Now        func() time.Time
	Log        *log.Logger
}

type Manager struct {
	cfg                       Config
	nodes, pods, rsets, ssets *client.Informer
	svcs, eps, jobs           *client.Informer

	Created, Deleted, Evicted atomic.Int64
}

var (
	podsRes, _  = api.ResourceByPlural("pods")
	nodesRes, _ = api.ResourceByPlural("nodes")
	rsRes, _    = api.ResourceByPlural("replicasets")
	ssRes, _    = api.ResourceByPlural("statefulsets")
	svcRes, _   = api.ResourceByPlural("services")
	epRes, _    = api.ResourceByPlural("endpoints")
	jobRes, _   = api.ResourceByPlural("jobs")
)

func New(cfg Config) *Manager {
	if cfg.Resync <= 0 {
		cfg.Resync = time.Second
	}
	if cfg.LeaseGrace <= 0 {
		cfg.LeaseGrace = 40 * time.Second
	}
	if cfg.EvictAfter <= 0 {
		cfg.EvictAfter = 5 * time.Minute
	}
	if cfg.Now == nil {
		cfg.Now = time.Now
	}
	if cfg.Log == nil {
		cfg.Log = log.Default()
	}
	return &Manager{
		cfg:   cfg,
		nodes: client.NewInformer(cfg.Client, nodesRes, ""),
		pods:  client.NewInformer(cfg.Client, podsRes, ""),
		rsets: client.NewInformer(cfg.Client, rsRes, ""),
		ssets: client.NewInformer(cfg.Client, ssRes, ""),
		svcs:  client.NewInformer(cfg.Client, svcRes, ""),
		eps:   client.NewInformer(cfg.Client, epRes, ""),
		jobs:  client.NewInformer(cfg.Client, jobRes, ""),
	}
}

// Run reconciles until ctx ends. Losing the API server is not fatal.
func (m *Manager) Run(ctx context.Context) error {
	for ctx.Err() == nil {
		began := time.Now()
		changed, err := m.sync(ctx)
		if err != nil {
			if ctx.Err() != nil {
				break
			}
			m.cfg.Log.Printf("sync: %v", err)
			sleep(ctx, m.cfg.Resync)
			continue
		}
		if err := m.Round(ctx); err != nil && ctx.Err() == nil {
			m.cfg.Log.Printf("reconcile: %v", err)
		}
		if !changed {
			sleep(ctx, m.cfg.Resync-time.Since(began))
		}
	}
	return ctx.Err()
}

// sync brings every copy up to date; it waits (up to Resync) only on the
// pods, the collection that changes most.
func (m *Manager) sync(ctx context.Context) (bool, error) {
	anyChanged := false
	for _, in := range []*client.Informer{m.nodes, m.rsets, m.ssets, m.svcs, m.eps, m.jobs} {
		changed, err := in.Sync(ctx, 0)
		if err != nil {
			return false, err
		}
		anyChanged = anyChanged || changed
	}
	changed, err := m.pods.Sync(ctx, m.cfg.Resync)
	return anyChanged || changed, err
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

// Round runs every loop once on the current copies.
func (m *Manager) Round(ctx context.Context) error {
	return errors.Join(
		m.replicaSets(ctx),
		m.statefulSets(ctx),
		m.reconcileJobs(ctx),
		m.nodeLifecycle(ctx),
		m.endpoints(ctx),
		m.collectGarbage(ctx),
	)
}

// controllerOf returns the owner reference that controls the object.
func controllerOf(o *api.Object) *api.OwnerReference {
	for i := range o.Metadata.OwnerReferences {
		if r := &o.Metadata.OwnerReferences[i]; r.Controller {
			return r
		}
	}
	return nil
}

// owned groups pods by the uid of their controlling owner.
func (m *Manager) owned() map[string][]*api.Object {
	out := map[string][]*api.Object{}
	for _, p := range m.pods.Items() {
		if r := controllerOf(p); r != nil {
			out[r.UID] = append(out[r.UID], p)
		}
	}
	return out
}

func terminal(st api.PodStatus) bool {
	return st.Phase == api.PodSucceeded || st.Phase == api.PodFailed
}

func podStatus(p *api.Object) api.PodStatus {
	st, _ := api.Decode[api.PodStatus](p.Status)
	return st
}

func podSpec(p *api.Object) api.PodSpec {
	spec, _ := api.Decode[api.PodSpec](p.Spec)
	return spec
}

// createPod stamps a pod from a template, owned by owner.
func (m *Manager) createPod(ctx context.Context, owner *api.Object, name string, labels map[string]string, spec api.PodSpec) error {
	pod := &api.Object{
		Metadata: api.Meta{
			Name:   name,
			Labels: labels,
			OwnerReferences: []api.OwnerReference{{
				Kind: owner.Kind, Name: owner.Metadata.Name, UID: owner.Metadata.UID, Controller: true,
			}},
		},
		Spec: api.Encode(spec),
	}
	out, err := m.cfg.Client.Create(ctx, podsRes, owner.Metadata.Namespace, pod)
	if err != nil {
		return err
	}
	m.Created.Add(1)
	m.pods.Put(out)
	return nil
}

// deletePod deletes exactly this version of the pod. A 404 or 409 means
// it is gone or was replaced meanwhile: nothing to do.
func (m *Manager) deletePod(ctx context.Context, p *api.Object, why string) error {
	return m.deleteObject(ctx, m.pods, podsRes, p, why)
}

// deleteObject deletes exactly this version of an object.
func (m *Manager) deleteObject(ctx context.Context, in *client.Informer, res api.Resource, p *api.Object, why string) error {
	err := m.cfg.Client.Delete(ctx, res, p.Metadata.Namespace, p.Metadata.Name, p.Metadata.ResourceVersion)
	switch client.Code(err) {
	case 0:
		if err != nil {
			return err
		}
	case http.StatusNotFound, http.StatusConflict:
		return nil
	default:
		return err
	}
	if res == podsRes {
		m.Deleted.Add(1)
	}
	in.Drop(p)
	m.cfg.Log.Printf("deleted %s %s/%s: %s", res.Kind, p.Metadata.Namespace, p.Metadata.Name, why)
	return nil
}

// updateStatus writes obj's status if it differs from what is stored in
// the copy; a 409 means the object changed and the next round redoes it.
func (m *Manager) updateStatus(ctx context.Context, in *client.Informer, res api.Resource, obj *api.Object, status any) error {
	next := api.Encode(status)
	if api.SameJSON(obj.Status, next) {
		return nil
	}
	o := *obj
	o.Status = next
	out, err := m.cfg.Client.UpdateStatus(ctx, res, &o)
	if code := client.Code(err); code == http.StatusConflict || code == http.StatusNotFound {
		return nil
	}
	if err != nil {
		return err
	}
	in.Put(out)
	return nil
}

func sorted(m map[string]*api.Object) []*api.Object {
	out := make([]*api.Object, 0, len(m))
	for _, o := range m {
		out = append(out, o)
	}
	sort.Slice(out, func(i, j int) bool {
		a, b := out[i].Metadata, out[j].Metadata
		if a.Namespace != b.Namespace {
			return a.Namespace < b.Namespace
		}
		return a.Name < b.Name
	})
	return out
}

// suffix is 5 characters for a generated pod name, from the alphabet
// Kubernetes uses (no vowels, no look-alikes: no accidental words).
func suffix() string {
	const alphabet = "bcdfghjklmnpqrstvwxz2456789"
	b := make([]byte, 5)
	rand.Read(b)
	for i := range b {
		b[i] = alphabet[int(b[i])%len(alphabet)]
	}
	return string(b)
}

func ready(p *api.Object) bool {
	st := podStatus(p)
	return st.Phase == api.PodRunning && st.Ready
}

func parseTime(s string) (time.Time, bool) {
	t, err := time.Parse(time.RFC3339Nano, s)
	return t, err == nil
}

func ordinal(set, pod string) (int, bool) {
	if len(pod) <= len(set)+1 || pod[:len(set)+1] != set+"-" {
		return 0, false
	}
	digits := pod[len(set)+1:]
	n, err := strconv.Atoi(digits)
	if err != nil || n < 0 || strconv.Itoa(n) != digits {
		return 0, false
	}
	return n, true
}
