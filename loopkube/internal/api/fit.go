package api

import (
	"fmt"
	"sort"
	"strings"
)

// Fit answers whether a pod may go to a node, given the pods already
// bound there. The scheduler uses it to choose a node; the store runs the
// same function again inside the bind transaction, on what is stored, so
// a scheduler working from a stale copy (or two schedulers at once) can
// never overcommit a node.
//
// A node must be Ready, not cordoned (spec.unschedulable), carry every
// label in the pod's nodeSelector, and have room for the pod's requests
// next to those of the pods bound to it that have not finished. A resource
// the node does not report (capacity 0) has no room; maxPods 0 means no
// limit on the count.
func Fit(node *Object, bound []*Object, pod *PodSpec) (Usage, error) {
	spec, err := Decode[NodeSpec](node.Spec)
	if err != nil {
		return Usage{}, err
	}
	st, err := Decode[NodeStatus](node.Status)
	if err != nil {
		return Usage{}, err
	}
	if !st.Ready {
		return Usage{}, misfit(ReasonNotReady, "node %s is not ready", node.Metadata.Name)
	}
	if spec.Unschedulable {
		return Usage{}, misfit(ReasonCordoned, "node %s is cordoned", node.Metadata.Name)
	}
	for _, k := range sortedKeys(pod.NodeSelector) {
		v, ok := node.Metadata.Labels[k]
		if k == NodeNameKey {
			v, ok = node.Metadata.Name, true
		}
		if !ok || v != pod.NodeSelector[k] {
			return Usage{}, misfit(ReasonSelector, "node %s does not have label %s=%s", node.Metadata.Name, k, pod.NodeSelector[k])
		}
	}
	used := UsageOf(node.Metadata.Name, bound)
	want := pod.Resources
	type check struct {
		reason          string
		used, want, cap int64
	}
	for _, c := range []check{
		{ReasonCPU, used.MilliCPU, want.MilliCPU, st.Capacity.MilliCPU},
		{ReasonMemory, used.MemoryBytes, want.MemoryBytes, st.Capacity.MemoryBytes},
		{ReasonPids, used.Pids, want.Pids, st.Capacity.Pids},
	} {
		if c.want > 0 && c.used+c.want > c.cap {
			return Usage{}, misfit(c.reason, "node %s: %s %d + %d > %d", node.Metadata.Name, c.reason, c.used, c.want, c.cap)
		}
	}
	if st.MaxPods > 0 && used.Pods+1 > st.MaxPods {
		return Usage{}, misfit(ReasonTooManyPods, "node %s already runs %d pods (max %d)", node.Metadata.Name, used.Pods, st.MaxPods)
	}
	return used, nil
}

// Why a pod does not fit a node.
const (
	ReasonNotReady    = "not ready"
	ReasonCordoned    = "cordoned"
	ReasonSelector    = "node selector"
	ReasonCPU         = "cpu"
	ReasonMemory      = "memory"
	ReasonPids        = "pids"
	ReasonTooManyPods = "too many pods"
	ReasonLease       = "lease expired"
)

// Misfit is Fit's refusal; Reason is one of the constants above.
type Misfit struct {
	Reason string
	Detail string
}

func (m *Misfit) Error() string { return m.Detail }

func misfit(reason, format string, args ...any) error {
	return &Misfit{Reason: reason, Detail: fmt.Sprintf(format, args...)}
}

// Usage is what the unfinished pods bound to a node request.
type Usage struct {
	Amounts
	Pods int64
}

// UsageOf adds up the pods bound to node that still hold their requests:
// every pod except Succeeded and Failed ones.
func UsageOf(node string, pods []*Object) Usage {
	var u Usage
	for _, p := range pods {
		spec, err := Decode[PodSpec](p.Spec)
		if err != nil || spec.NodeName != node {
			continue
		}
		st, _ := Decode[PodStatus](p.Status)
		if st.Phase == PodSucceeded || st.Phase == PodFailed {
			continue
		}
		u.MilliCPU += spec.Resources.MilliCPU
		u.MemoryBytes += spec.Resources.MemoryBytes
		u.Pids += spec.Resources.Pids
		u.Pods++
	}
	return u
}

// Summarize turns the reasons nodes were refused into one message, the way
// Kubernetes words it: "0/3 nodes are available: 2 cpu, 1 node selector."
func Summarize(nodes int, reasons map[string]int) string {
	if nodes == 0 {
		return "0/0 nodes are available: no nodes registered."
	}
	keys := sortedKeys(reasons)
	sort.SliceStable(keys, func(i, j int) bool { return reasons[keys[i]] > reasons[keys[j]] })
	parts := make([]string, 0, len(keys))
	for _, k := range keys {
		parts = append(parts, fmt.Sprintf("%d %s", reasons[k], k))
	}
	return fmt.Sprintf("0/%d nodes are available: %s.", nodes, strings.Join(parts, ", "))
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
