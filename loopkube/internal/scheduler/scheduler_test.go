package scheduler

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

const gi = 1 << 30
const mi = 1 << 20

func node(name string, cpu, mem int64, beat time.Time, mutate func(*api.Object)) *api.Object {
	n := &api.Object{
		Metadata: api.Meta{Name: name},
		Spec:     api.Encode(api.NodeSpec{}),
		Status: api.Encode(api.NodeStatus{
			Capacity: api.Amounts{MilliCPU: cpu, MemoryBytes: mem, Pids: 10_000}, MaxPods: 110,
			Ready: true, HeartbeatTime: beat.UTC().Format(time.RFC3339Nano),
		}),
	}
	if mutate != nil {
		mutate(n)
	}
	return n
}

func boundPod(name, node string, cpu, mem int64) *api.Object {
	return &api.Object{Metadata: api.Meta{Name: name, Namespace: "default"},
		Spec: api.Encode(api.PodSpec{Image: "i", NodeName: node, Resources: api.Amounts{MilliCPU: cpu, MemoryBytes: mem}})}
}

func TestChooseTheLeastLoadedNodeThatFits(t *testing.T) {
	now := time.Now()
	s := New(Config{Now: func() time.Time { return now }, Log: log.New(io.Discard, "", 0)})
	nodes := []*api.Object{
		node("a", 4000, 8*gi, now, nil),
		node("b", 2000, 4*gi, now, nil),
		node("c", 8000, 16*gi, now.Add(-time.Minute), nil), // lease expired
		node("d", 8000, 16*gi, now, func(n *api.Object) { n.Spec = api.Encode(api.NodeSpec{Unschedulable: true}) }),
		node("e", 8000, 16*gi, now, func(n *api.Object) { n.Metadata.Labels = map[string]string{"disk": "ssd"} }),
	}
	pods := []*api.Object{
		boundPod("x", "a", 3000, 2*gi), // a: 75% cpu, 25% memory
		boundPod("y", "e", 7000, 14*gi),
	}
	want := &api.PodSpec{Image: "i", Resources: api.Amounts{MilliCPU: 500, MemoryBytes: gi}}
	// a after: (3500/4000 + 3/8)/2 = 0.625; b after: (500/2000 + 1/4)/2 = 0.25.
	if got, why := s.choose(nodes, pods, want); got != "b" {
		t.Fatalf("chose %q (%s), want b", got, why)
	}
	// With b full, a is the only one left.
	full := append(pods, boundPod("z", "b", 1800, 0))
	if got, why := s.choose(nodes, full, want); got != "a" {
		t.Fatalf("chose %q (%s), want a", got, why)
	}
	// The selector leaves only e, which is full.
	ssd := &api.PodSpec{Image: "i", NodeSelector: map[string]string{"disk": "ssd"}, Resources: api.Amounts{MilliCPU: 2000}}
	got, why := s.choose(nodes, pods, ssd)
	if got != "" || why != "0/5 nodes are available: 2 node selector, 1 cordoned, 1 cpu, 1 lease expired." {
		t.Fatalf("chose %q: %q", got, why)
	}
	// Ties go to the first name, every time.
	ties := []*api.Object{node("p", 1000, gi, now, nil), node("q", 1000, gi, now, nil)}
	for range 5 {
		if got, _ := s.choose(ties, nil, want); got != "p" {
			t.Fatalf("tie went to %q", got)
		}
	}
	// No nodes at all.
	if _, why := s.choose(nil, nil, want); !strings.Contains(why, "0/0") {
		t.Fatalf("no nodes: %q", why)
	}
}

func TestLoad(t *testing.T) {
	st := api.NodeStatus{Capacity: api.Amounts{MilliCPU: 1000, MemoryBytes: 1000}}
	if got := load(api.Usage{Amounts: api.Amounts{MilliCPU: 200, MemoryBytes: 600}}, api.Amounts{MilliCPU: 300}, st); got != 0.55 {
		t.Fatalf("load %v, want (0.5 + 0.6)/2", got)
	}
	cpuOnly := api.NodeStatus{Capacity: api.Amounts{MilliCPU: 1000}}
	if got := load(api.Usage{Amounts: api.Amounts{MilliCPU: 200}}, api.Amounts{MilliCPU: 300}, cpuOnly); got != 0.5 {
		t.Fatalf("cpu-only load %v", got)
	}
	if got := load(api.Usage{Pods: 4}, api.Amounts{}, api.NodeStatus{}); got != 5 {
		t.Fatalf("count-only load %v", got)
	}
}

// cluster is a loopdb and an API server with admin and scheduler tokens.
type cluster struct {
	t     *testing.T
	url   string
	admin *client.Client
}

func hash(token string) string {
	h := sha256.Sum256([]byte(token))
	return hex.EncodeToString(h[:])
}

var (
	podsR, _  = api.ResourceByPlural("pods")
	nodesR, _ = api.ResourceByPlural("nodes")
)

func newCluster(t *testing.T) *cluster {
	t.Helper()
	dbAdmin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	dbKube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, dbAdmin, dbKube)
	if err := store.Migrate(context.Background(), pg.Config{Addr: db.Addr, User: dbAdmin.Name, Password: dbAdmin.Password}, dbKube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: dbKube.Name, Password: dbKube.Password}})
	t.Cleanup(st.Close)
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s scheduler\n", hash("admin-token"), hash("sched-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	return &cluster{t: t, url: ts.URL, admin: client.New(ts.URL, "admin-token")}
}

func (c *cluster) start() *Scheduler {
	c.t.Helper()
	s := New(Config{Client: client.New(c.url, "sched-token"), Resync: 50 * time.Millisecond, Log: log.New(io.Discard, "", 0)})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { s.Run(ctx); close(done) }()
	c.t.Cleanup(func() { cancel(); <-done })
	return s
}

func (c *cluster) node(n *api.Object) {
	c.t.Helper()
	if _, err := c.admin.Create(context.Background(), nodesR, "", n); err != nil {
		c.t.Fatal(err)
	}
}

func (c *cluster) pod(name string, spec api.PodSpec) {
	c.t.Helper()
	if spec.Image == "" {
		spec.Image = "i"
	}
	if _, err := c.admin.Create(context.Background(), podsR, "default", &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(spec)}); err != nil {
		c.t.Fatal(err)
	}
}

func (c *cluster) pods() []*api.Object {
	c.t.Helper()
	l, err := c.admin.List(context.Background(), podsR, "default")
	if err != nil {
		c.t.Fatal(err)
	}
	return l.Items
}

func (c *cluster) get(name string) (api.PodSpec, api.PodStatus) {
	c.t.Helper()
	o, err := c.admin.Get(context.Background(), podsR, "default", name)
	if err != nil {
		c.t.Fatal(err)
	}
	spec, _ := api.Decode[api.PodSpec](o.Spec)
	st, _ := api.Decode[api.PodStatus](o.Status)
	return spec, st
}

func eventually(t *testing.T, timeout time.Duration, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// The plan's evidence: 100 pods on 3 nodes, two schedulers at once, no
// node over capacity, no pod bound twice.
func TestHundredPodsThreeNodesTwoSchedulers(t *testing.T) {
	c := newCluster(t)
	now := time.Now().Add(time.Hour) // leases fresh for the whole test
	capacity := map[string]api.Amounts{
		"n1": {MilliCPU: 4000, MemoryBytes: 6 * gi},
		"n2": {MilliCPU: 2000, MemoryBytes: 4 * gi},
		"n3": {MilliCPU: 2000, MemoryBytes: 3 * gi},
	}
	for name, a := range capacity {
		c.node(node(name, a.MilliCPU, a.MemoryBytes, now, nil))
	}
	// 100 pods asking for 7000m of 8000m and about 10 GiB of 13: they
	// fit, but not if a node is overfilled.
	var wantCPU, wantMem int64
	for i := range 100 {
		r := api.Amounts{MilliCPU: 40 + int64(i%5)*15, MemoryBytes: int64(64+(i%4)*24) * mi}
		wantCPU += r.MilliCPU
		wantMem += r.MemoryBytes
		c.pod(fmt.Sprintf("p%03d", i), api.PodSpec{Resources: r})
	}
	t.Logf("requests: %dm cpu, %d MiB", wantCPU, wantMem/mi)

	// Watch every change from the start, to count binds per pod.
	ctx := context.Background()
	first, err := c.admin.List(ctx, podsR, "default")
	if err != nil {
		t.Fatal(err)
	}
	a, b := c.start(), c.start()
	eventually(t, 60*time.Second, "100 pods bound", func() bool {
		for _, p := range c.pods() {
			if spec, _ := api.Decode[api.PodSpec](p.Spec); spec.NodeName == "" {
				return false
			}
		}
		return true
	})

	pods := c.pods()
	for name, cap := range capacity {
		u := api.UsageOf(name, pods)
		t.Logf("%s: %d pods, %d/%dm cpu, %d/%d MiB", name, u.Pods, u.MilliCPU, cap.MilliCPU, u.MemoryBytes/mi, cap.MemoryBytes/mi)
		if u.MilliCPU > cap.MilliCPU || u.MemoryBytes > cap.MemoryBytes {
			t.Errorf("%s is over capacity", name)
		}
		if u.Pods == 0 {
			t.Errorf("%s got no pods: least loaded should spread them", name)
		}
	}
	t.Logf("binds: %d + %d, conflicts: %d + %d", a.Binds.Load(), b.Binds.Load(), a.Conflicts.Load(), b.Conflicts.Load())
	if got := a.Binds.Load() + b.Binds.Load(); got != 100 {
		t.Errorf("%d successful binds for 100 pods", got)
	}
	// Every pod went from unbound to bound exactly once in the event log.
	binds := map[string]int{}
	rv := first.ResourceVersion
	for {
		w, err := c.admin.Watch(ctx, podsR, "default", rv, 0)
		if err != nil {
			t.Fatal(err)
		}
		for _, e := range w.Events {
			if spec, _ := api.Decode[api.PodSpec](e.Object.Spec); e.Type == "MODIFIED" && spec.NodeName != "" {
				binds[e.Object.Metadata.Name]++
			}
		}
		if len(w.Events) == 0 {
			break
		}
		rv = w.ResourceVersion
	}
	for _, p := range pods {
		// Later MODIFIED events (none here: no agent) would also carry
		// nodeName; with no agent, the bind is the only change.
		if binds[p.Metadata.Name] != 1 {
			t.Errorf("%s: %d bind events", p.Metadata.Name, binds[p.Metadata.Name])
		}
	}
}

func TestAPodNoNodeFitsStaysPendingWithAReason(t *testing.T) {
	c := newCluster(t)
	fresh := time.Now().Add(time.Hour)
	c.node(node("small", 2000, 4*gi, fresh, nil))
	c.node(node("down", 64000, 64*gi, fresh, func(n *api.Object) {
		st, _ := api.Decode[api.NodeStatus](n.Status)
		st.Ready = false
		n.Status = api.Encode(st)
	}))
	c.node(node("stale", 64000, 64*gi, time.Now().Add(-time.Hour), nil))
	c.pod("big", api.PodSpec{Resources: api.Amounts{MilliCPU: 16000}})
	c.pod("ok", api.PodSpec{Resources: api.Amounts{MilliCPU: 500}})
	s := c.start()

	eventually(t, 10*time.Second, "big marked unschedulable", func() bool {
		_, st := c.get("big")
		return st.Reason == ReasonUnschedulable
	})
	spec, st := c.get("big")
	if spec.NodeName != "" || st.Phase != api.PodPending || st.Message != "0/3 nodes are available: 1 cpu, 1 lease expired, 1 not ready." {
		t.Fatalf("big: node %q, status %+v", spec.NodeName, st)
	}
	// ok is bound later in the same round as big's reason is written.
	eventually(t, 10*time.Second, "ok bound to small", func() bool { s, _ := c.get("ok"); return s.NodeName == "small" })
	// The status is written once per reason, not every round.
	o, _ := c.admin.Get(context.Background(), podsR, "default", "big")
	time.Sleep(500 * time.Millisecond)
	if again, _ := c.admin.Get(context.Background(), podsR, "default", "big"); again.Metadata.ResourceVersion != o.Metadata.ResourceVersion {
		t.Fatal("the scheduler rewrites an unchanged reason")
	}

	// A node with room arrives: big is placed, and the reason goes away.
	c.node(node("large", 32000, 64*gi, fresh, nil))
	eventually(t, 10*time.Second, "big bound", func() bool {
		spec, _ := c.get("big")
		return spec.NodeName == "large"
	})
	if _, st := c.get("big"); st.Reason != "" || st.Message != "" {
		t.Fatalf("after binding, status still says %+v", st)
	}
	if s.Binds.Load() != 2 {
		t.Fatalf("%d binds", s.Binds.Load())
	}
}

// Finished pods give their room back; pods that finished are never
// scheduled again.
func TestFinishedPodsFreeTheirRoom(t *testing.T) {
	c := newCluster(t)
	c.node(node("n", 1000, gi, time.Now().Add(time.Hour), nil))
	c.pod("first", api.PodSpec{Resources: api.Amounts{MilliCPU: 800}})
	c.start()
	eventually(t, 10*time.Second, "first bound", func() bool { s, _ := c.get("first"); return s.NodeName == "n" })
	c.pod("second", api.PodSpec{Resources: api.Amounts{MilliCPU: 800}})
	eventually(t, 10*time.Second, "second waits", func() bool { _, st := c.get("second"); return st.Reason == ReasonUnschedulable })
	ctx := context.Background()
	o, _ := c.admin.Get(ctx, podsR, "default", "first")
	o.Status = api.Encode(api.PodStatus{Phase: api.PodSucceeded})
	if _, err := c.admin.UpdateStatus(ctx, podsR, o); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "second bound", func() bool { s, _ := c.get("second"); return s.NodeName == "n" })

	// An unbound pod that has already failed is left alone. It is created
	// Failed: creating it first and marking it after would race the
	// scheduler.
	if _, err := c.admin.Create(ctx, podsR, "default", &api.Object{Metadata: api.Meta{Name: "dead"},
		Spec: api.Encode(api.PodSpec{Image: "i"}), Status: api.Encode(api.PodStatus{Phase: api.PodFailed})}); err != nil {
		t.Fatal(err)
	}
	time.Sleep(300 * time.Millisecond)
	if spec, _ := c.get("dead"); spec.NodeName != "" {
		t.Fatal("a failed pod was scheduled")
	}
}

// Many schedulers, a node that fits only some of the pods: the store's
// check is what keeps the node within capacity.
func TestManySchedulersOneTightNode(t *testing.T) {
	c := newCluster(t)
	c.node(node("tight", 1000, gi, time.Now().Add(time.Hour), nil))
	for i := range 10 {
		c.pod(fmt.Sprintf("p%d", i), api.PodSpec{Resources: api.Amounts{MilliCPU: 300}})
	}
	var all []*Scheduler
	for range 4 {
		all = append(all, c.start())
	}
	eventually(t, 10*time.Second, "7 pods marked unschedulable", func() bool {
		n := 0
		for _, p := range c.pods() {
			if st, _ := api.Decode[api.PodStatus](p.Status); st.Reason == ReasonUnschedulable {
				n++
			}
		}
		return n == 7
	})
	u := api.UsageOf("tight", c.pods())
	var binds int64
	for _, s := range all {
		binds += s.Binds.Load()
	}
	if u.Pods != 3 || u.MilliCPU != 900 || binds != 3 {
		t.Fatalf("node holds %+v after %d binds; want 3 pods, 900m", u, binds)
	}
}

// A lone scheduler counts its own binds within a round: it never asks the
// API server for room it already gave away, so it never gets a 409.
func TestALoneSchedulerNeverConflicts(t *testing.T) {
	c := newCluster(t)
	fresh := time.Now().Add(time.Hour)
	c.node(node("a", 1000, gi, fresh, nil))
	c.node(node("b", 1000, gi, fresh, nil))
	for i := range 30 {
		c.pod(fmt.Sprintf("p%02d", i), api.PodSpec{Resources: api.Amounts{MilliCPU: 100}})
	}
	s := c.start()
	eventually(t, 20*time.Second, "20 bound, 10 unschedulable", func() bool {
		bound, waiting := 0, 0
		for _, p := range c.pods() {
			spec, _ := api.Decode[api.PodSpec](p.Spec)
			st, _ := api.Decode[api.PodStatus](p.Status)
			if spec.NodeName != "" {
				bound++
			} else if st.Reason == ReasonUnschedulable {
				waiting++
			}
		}
		return bound == 20 && waiting == 10
	})
	if s.Conflicts.Load() != 0 || s.Binds.Load() != 20 {
		t.Fatalf("%d binds, %d conflicts", s.Binds.Load(), s.Conflicts.Load())
	}
	if a, b := api.UsageOf("a", c.pods()), api.UsageOf("b", c.pods()); a.Pods != 10 || b.Pods != 10 {
		t.Fatalf("a %d pods, b %d", a.Pods, b.Pods)
	}
}

// When room is short, the pod that has waited longest gets it.
func TestOlderPodsFirst(t *testing.T) {
	c := newCluster(t)
	c.pod("old", api.PodSpec{Resources: api.Amounts{MilliCPU: 800}})
	time.Sleep(1100 * time.Millisecond) // creationTimestamp has whole seconds
	c.pod("new", api.PodSpec{Resources: api.Amounts{MilliCPU: 800}})
	c.node(node("n", 1000, gi, time.Now().Add(time.Hour), nil))
	c.start()
	eventually(t, 10*time.Second, "one bound", func() bool {
		a, _ := c.get("old")
		b, _ := c.get("new")
		return a.NodeName != "" || b.NodeName != ""
	})
	if spec, _ := c.get("old"); spec.NodeName != "n" {
		t.Fatal("the newer pod took the room")
	}
}

// A pod that already has a node (bound by someone else, or created with
// nodeName) is not the scheduler's business, even on a node with room.
func TestBoundPodsAreLeftAlone(t *testing.T) {
	c := newCluster(t)
	c.node(node("big", 64000, 64*gi, time.Now().Add(time.Hour), nil))
	c.pod("placed", api.PodSpec{NodeName: "big", Resources: api.Amounts{MilliCPU: 100}})
	s := c.start()
	time.Sleep(500 * time.Millisecond) // several rounds
	if s.Binds.Load() != 0 || s.Conflicts.Load() != 0 {
		t.Fatalf("%d binds, %d conflicts for a pod that was already bound", s.Binds.Load(), s.Conflicts.Load())
	}
}
