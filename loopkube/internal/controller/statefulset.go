package controller

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"strconv"

	"loopkube/internal/api"
)

// statefulSets gives each stateful set pods <set>-0 ... <set>-(n-1):
//
//   - Created in order, one at a time: <set>-i only once <set>-0 ...
//     <set>-(i-1) are Running and Ready (a database replica joins a
//     primary that is up). Scaling down removes the highest ordinal
//     first, one per round.
//   - Each pod has its own volume, data-<set>-<i>, on its node.
//   - Pinned: once <set>-i has been bound to a node, every later <set>-i
//     goes to that node (status.nodes), because its volume is there.
//
// A stateful set pod is never moved off a node that stops answering
// (nodeLifecycle skips them): the node may only be cut off from the API
// server, its old pod still running and writing. Starting a second copy
// elsewhere is how two primaries end up writing (split brain). Kubernetes
// makes the same choice; an admin who knows the node is dead deletes the
// pod and moves the data.
func (m *Manager) statefulSets(ctx context.Context) error {
	owned := m.owned()
	var errs []error
	for _, ss := range sorted(m.ssets.Items()) {
		if err := m.statefulSet(ctx, ss, owned[ss.Metadata.UID]); err != nil {
			errs = append(errs, fmt.Errorf("statefulset %s/%s: %w", ss.Metadata.Namespace, ss.Metadata.Name, err))
		}
	}
	return errors.Join(errs...)
}

// VolumeName is the volume of one ordinal of a stateful set.
func VolumeName(set string, i int) string { return "data-" + set + "-" + strconv.Itoa(i) }

func (m *Manager) statefulSet(ctx context.Context, ss *api.Object, pods []*api.Object) error {
	spec, err := api.Decode[api.StatefulSetSpec](ss.Spec)
	if err != nil {
		return err
	}
	old, _ := api.Decode[api.StatefulSetStatus](ss.Status)
	st := api.StatefulSetStatus{Nodes: maps.Clone(old.Nodes), ObservedGeneration: ss.Metadata.Generation}
	if st.Nodes == nil {
		st.Nodes = map[string]string{}
	}

	byOrdinal := map[int]*api.Object{}
	highest := -1
	for _, p := range pods {
		i, ok := ordinal(ss.Metadata.Name, p.Metadata.Name)
		if !ok {
			continue
		}
		// Pin first, before anything else can happen to the pod.
		if node := podSpec(p).NodeName; node != "" && st.Nodes[strconv.Itoa(i)] == "" {
			st.Nodes[strconv.Itoa(i)] = node
		}
		if terminal(podStatus(p)) {
			if err := m.deletePod(ctx, p, "finished; it will be created again"); err != nil {
				return err
			}
			continue
		}
		byOrdinal[i] = p
		highest = max(highest, i)
	}
	// The pins are written before any pod is created from them, so a new
	// pod never goes out unpinned while its pin waits to be saved.
	if err := m.updateStatus(ctx, m.ssets, ssRes, ss, withCounts(st, byOrdinal)); err != nil {
		return err
	}

	// Scale down: the highest ordinal past replicas, one per round.
	if highest >= spec.Replicas {
		return m.deletePod(ctx, byOrdinal[highest], "scaled down")
	}
	// Scale up / replace: the lowest missing ordinal, once all below it
	// are Running and Ready.
	for i := range spec.Replicas {
		p := byOrdinal[i]
		if p == nil {
			return m.createPod(ctx, ss, fmt.Sprintf("%s-%d", ss.Metadata.Name, i), spec.Template.Labels, m.statefulPod(ss, &spec, st.Nodes, i))
		}
		if !ready(p) {
			return nil
		}
	}
	return nil
}

// statefulPod is the template's spec plus the ordinal's volume and pin.
func (m *Manager) statefulPod(ss *api.Object, spec *api.StatefulSetSpec, pins map[string]string, i int) api.PodSpec {
	ps := spec.Template.Spec
	ps.Volumes = append([]api.PodVolume(nil), ps.Volumes...)
	if spec.VolumeMount != "" {
		ps.Volumes = append(ps.Volumes, api.PodVolume{Name: VolumeName(ss.Metadata.Name, i), MountPath: spec.VolumeMount})
	}
	if node := pins[strconv.Itoa(i)]; node != "" {
		ps.NodeSelector = maps.Clone(ps.NodeSelector)
		if ps.NodeSelector == nil {
			ps.NodeSelector = map[string]string{}
		}
		ps.NodeSelector[api.NodeNameKey] = node
	}
	return ps
}

func withCounts(st api.StatefulSetStatus, pods map[int]*api.Object) api.StatefulSetStatus {
	for _, p := range pods {
		st.Replicas++
		if ready(p) {
			st.ReadyReplicas++
		}
	}
	return st
}
