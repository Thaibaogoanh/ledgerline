package controller

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

// nodeLifecycle watches the leases. A node whose heartbeat is older than
// LeaseGrace becomes NotReady (the scheduler stops placing pods there);
// one NotReady for EvictAfter loses its pods, except stateful set pods
// (statefulset.go says why). The agent's next renewal makes it Ready
// again: the agent writes the whole status, NotReadySince included.
//
// Times are compared across clocks (the agent's heartbeat, this
// process's now), so the grace must be much larger than any clock skew.
func (m *Manager) nodeLifecycle(ctx context.Context) error {
	now := m.cfg.Now()
	var errs []error
	for _, n := range sorted(m.nodes.Items()) {
		st, err := api.Decode[api.NodeStatus](n.Status)
		if err != nil {
			continue
		}
		beat, ok := parseTime(st.HeartbeatTime)
		if st.Ready && (!ok || now.Sub(beat) > m.cfg.LeaseGrace) {
			st.Ready = false
			st.NotReadySince = now.UTC().Format(time.RFC3339Nano)
			st.Message = fmt.Sprintf("lease expired: no heartbeat since %s", st.HeartbeatTime)
			if err := m.updateStatus(ctx, m.nodes, nodesRes, n, st); err != nil {
				errs = append(errs, err)
			} else {
				m.cfg.Log.Printf("node %s is NotReady: %s", n.Metadata.Name, st.Message)
			}
			continue
		}
		since, ok := parseTime(st.NotReadySince)
		if !st.Ready && ok && now.Sub(since) > m.cfg.EvictAfter {
			if err := m.evict(ctx, n.Metadata.Name); err != nil {
				errs = append(errs, err)
			}
		}
	}
	return errors.Join(errs...)
}

// evict deletes the pods bound to a node that has been NotReady too long,
// after reading the node again: deleting pods is not undone, so a stale
// copy must not be the reason.
func (m *Manager) evict(ctx context.Context, node string) error {
	fresh, err := m.cfg.Client.Get(ctx, nodesRes, "", node)
	if client.Code(err) == http.StatusNotFound {
		return nil
	}
	if err != nil {
		return err
	}
	st, _ := api.Decode[api.NodeStatus](fresh.Status)
	since, ok := parseTime(st.NotReadySince)
	if st.Ready || !ok || m.cfg.Now().Sub(since) <= m.cfg.EvictAfter {
		return nil // came back meanwhile
	}
	for _, p := range sorted(m.pods.Items()) {
		if podSpec(p).NodeName != node || terminal(podStatus(p)) {
			continue
		}
		if r := controllerOf(p); r != nil && r.Kind == "StatefulSet" {
			continue // never moved: see statefulset.go
		}
		if err := m.deletePod(ctx, p, "node "+node+" is lost"); err != nil {
			return err
		}
		m.Evicted.Add(1)
	}
	return nil
}

// collectGarbage deletes pods whose controlling replica set, stateful
// set or job no longer exists (deleting a replica set deletes its pods), and
// endpoints whose service is gone. The owner is read again before: a copy
// that has not seen a new owner yet must not cost its dependents.
func (m *Manager) collectGarbage(ctx context.Context) error {
	exists := map[string]bool{}
	for _, in := range []*client.Informer{m.rsets, m.ssets, m.svcs, m.jobs} {
		for _, o := range in.Items() {
			exists[o.Metadata.UID] = true
		}
	}
	var errs []error
	type dependent struct {
		obj *api.Object
		in  *client.Informer
		res api.Resource
	}
	var all []dependent
	for _, p := range sorted(m.pods.Items()) {
		all = append(all, dependent{p, m.pods, podsRes})
	}
	for _, e := range sorted(m.eps.Items()) {
		all = append(all, dependent{e, m.eps, epRes})
	}
	for _, d := range all {
		p := d.obj
		r := controllerOf(p)
		if r == nil || exists[r.UID] {
			continue
		}
		res, ok := map[string]api.Resource{"ReplicaSet": rsRes, "StatefulSet": ssRes, "Service": svcRes, "Job": jobRes}[r.Kind]
		if !ok {
			continue
		}
		owner, err := m.cfg.Client.Get(ctx, res, p.Metadata.Namespace, r.Name)
		if err == nil && owner.Metadata.UID == r.UID {
			continue // it exists; our copy is behind
		}
		if err != nil && client.Code(err) != http.StatusNotFound {
			errs = append(errs, err)
			continue
		}
		if err := m.deleteObject(ctx, d.in, d.res, p, fmt.Sprintf("its %s %s is gone", r.Kind, r.Name)); err != nil {
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}
