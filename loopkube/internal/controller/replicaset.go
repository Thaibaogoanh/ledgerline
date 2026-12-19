package controller

import (
	"context"
	"errors"
	"fmt"
	"sort"

	"loopkube/internal/api"
)

// replicaSets makes each replica set own exactly `replicas` unfinished
// pods. Pods count only through their owner reference: a pod someone else
// created with matching labels is not adopted (Kubernetes adopts; loopkube
// keeps ownership explicit).
func (m *Manager) replicaSets(ctx context.Context) error {
	owned := m.owned()
	var errs []error
	for _, rs := range sorted(m.rsets.Items()) {
		if err := m.replicaSet(ctx, rs, owned[rs.Metadata.UID]); err != nil {
			errs = append(errs, fmt.Errorf("replicaset %s/%s: %w", rs.Metadata.Namespace, rs.Metadata.Name, err))
		}
	}
	return errors.Join(errs...)
}

func (m *Manager) replicaSet(ctx context.Context, rs *api.Object, pods []*api.Object) error {
	spec, err := api.Decode[api.ReplicaSetSpec](rs.Spec)
	if err != nil {
		return err
	}
	var active []*api.Object
	for _, p := range pods {
		if terminal(podStatus(p)) {
			// Finished pods of a replica set are replaced; the record of
			// how they ended is in the events and the agent's log.
			if err := m.deletePod(ctx, p, "finished"); err != nil {
				return err
			}
			continue
		}
		active = append(active, p)
	}

	switch diff := spec.Replicas - len(active); {
	case diff > 0:
		for range diff {
			name := rs.Metadata.Name + "-" + suffix()
			if err := m.createPod(ctx, rs, name, spec.Template.Labels, spec.Template.Spec); err != nil {
				return err // a name clash too: the next round tries again
			}
		}
	case diff < 0:
		sort.SliceStable(active, func(i, j int) bool { return deleteFirst(active[i], active[j]) })
		for _, p := range active[:-diff] {
			if err := m.deletePod(ctx, p, "scaled down"); err != nil {
				return err
			}
		}
		active = active[-diff:]
	}

	st := api.ReplicaSetStatus{ObservedGeneration: rs.Metadata.Generation}
	for _, p := range m.owned()[rs.Metadata.UID] {
		if terminal(podStatus(p)) {
			continue
		}
		st.Replicas++
		if ready(p) {
			st.ReadyReplicas++
		}
	}
	return m.updateStatus(ctx, m.rsets, rsRes, rs, st)
}

// deleteFirst orders pods for scaling down the way Kubernetes does, in
// short: the ones doing the least useful work go first. Unbound before
// bound, not ready before ready, then the newest.
func deleteFirst(a, b *api.Object) bool {
	ab, bb := podSpec(a).NodeName != "", podSpec(b).NodeName != ""
	if ab != bb {
		return !ab
	}
	ar, br := ready(a), ready(b)
	if ar != br {
		return !ar
	}
	if a.Metadata.CreationTimestamp != b.Metadata.CreationTimestamp {
		return a.Metadata.CreationTimestamp > b.Metadata.CreationTimestamp
	}
	return a.Metadata.Name > b.Metadata.Name
}
