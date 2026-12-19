package controller

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log"
	"net/http/httptest"
	"sort"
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

// cluster: loopdb, an API server with admin and controller tokens. There
// are no agents and no scheduler: tests play them, by binding pods and
// writing heartbeats and pod statuses, so each one controls exactly when
// a node goes quiet or a pod becomes ready.
type cluster struct {
	t     *testing.T
	url   string
	admin *client.Client
	ctl   *client.Client
}

func hash(s string) string { h := sha256.Sum256([]byte(s)); return hex.EncodeToString(h[:]) }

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
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s controller\n", hash("admin-token"), hash("ctl-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	return &cluster{t: t, url: ts.URL, admin: client.New(ts.URL, "admin-token"), ctl: client.New(ts.URL, "ctl-token")}
}

func (c *cluster) manager(tweak func(*Config)) *Manager {
	cfg := Config{Client: c.ctl, Resync: 50 * time.Millisecond, LeaseGrace: time.Hour, EvictAfter: time.Hour, Log: log.New(io.Discard, "", 0)}
	if testing.Verbose() {
		cfg.Log = log.New(testWriter{c.t}, "ctl: ", log.Lmicroseconds)
	}
	if tweak != nil {
		tweak(&cfg)
	}
	return New(cfg)
}

func (c *cluster) start(tweak func(*Config)) *Manager {
	m := c.manager(tweak)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { m.Run(ctx); close(done) }()
	c.t.Cleanup(func() { cancel(); <-done })
	return m
}

type testWriter struct{ t *testing.T }

func (w testWriter) Write(b []byte) (int, error) {
	w.t.Log(strings.TrimSpace(string(b)))
	return len(b), nil
}

var ctx = context.Background()

func (c *cluster) create(res api.Resource, name string, spec any) *api.Object {
	c.t.Helper()
	ns := ""
	if res.Namespaced {
		ns = "default"
	}
	o, err := c.admin.Create(ctx, res, ns, &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(spec)})
	if err != nil {
		c.t.Fatal(err)
	}
	return o
}

// node registers a node with a heartbeat at beat.
func (c *cluster) node(name string, beat time.Time) {
	c.t.Helper()
	_, err := c.admin.Create(ctx, nodesRes, "", &api.Object{Metadata: api.Meta{Name: name},
		Status: api.Encode(api.NodeStatus{Capacity: api.Amounts{MilliCPU: 64000, MemoryBytes: 64 << 30}, Ready: true,
			HeartbeatTime: beat.UTC().Format(time.RFC3339Nano)})})
	if err != nil {
		c.t.Fatal(err)
	}
}

func (c *cluster) nodeStatus(name string) api.NodeStatus {
	c.t.Helper()
	n, err := c.admin.Get(ctx, nodesRes, "", name)
	if err != nil {
		c.t.Fatal(err)
	}
	st, _ := api.Decode[api.NodeStatus](n.Status)
	return st
}

func (c *cluster) pods() []*api.Object {
	c.t.Helper()
	l, err := c.admin.List(ctx, podsRes, "default")
	if err != nil {
		c.t.Fatal(err)
	}
	return l.Items
}

func (c *cluster) podsOf(owner *api.Object) []*api.Object {
	var out []*api.Object
	for _, p := range c.pods() {
		if r := controllerOf(p); r != nil && r.UID == owner.Metadata.UID {
			out = append(out, p)
		}
	}
	return out
}

func names(pods []*api.Object) []string {
	var out []string
	for _, p := range pods {
		out = append(out, p.Metadata.Name)
	}
	sort.Strings(out)
	return out
}

// setPod writes a pod's status as an agent would.
func (c *cluster) setPod(name string, st api.PodStatus) {
	c.t.Helper()
	p, err := c.admin.Get(ctx, podsRes, "default", name)
	if err != nil {
		c.t.Fatal(err)
	}
	p.Status = api.Encode(st)
	if _, err := c.admin.UpdateStatus(ctx, podsRes, p); err != nil {
		c.t.Fatal(err)
	}
}

func (c *cluster) bind(name, node string) {
	c.t.Helper()
	if _, err := c.admin.Bind(ctx, "default", name, node); err != nil {
		c.t.Fatal(err)
	}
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

func rsSpec(replicas int) api.ReplicaSetSpec {
	return api.ReplicaSetSpec{Replicas: replicas, Selector: map[string]string{"app": "web"},
		Template: api.PodTemplate{Labels: map[string]string{"app": "web"}, Spec: api.PodSpec{Image: "web"}}}
}

func (c *cluster) scale(res api.Resource, name string, replicas int) {
	c.t.Helper()
	// Read, change, write; a 409 (the controller wrote the status
	// meanwhile) means read again, as any client must.
	for {
		o, err := c.admin.Get(ctx, res, "default", name)
		if err != nil {
			c.t.Fatal(err)
		}
		spec, _ := api.Decode[map[string]any](o.Spec)
		spec["replicas"] = replicas
		o.Spec = api.Encode(spec)
		_, err = c.admin.Update(ctx, res, o)
		if client.Code(err) == 409 {
			continue
		}
		if err != nil {
			c.t.Fatal(err)
		}
		return
	}
}

func TestReplicaSetKeepsItsCount(t *testing.T) {
	c := newCluster(t)
	rs := c.create(rsRes, "web", rsSpec(3))
	c.start(nil)
	count := func(n int) func() bool { return func() bool { return len(c.podsOf(rs)) == n } }
	eventually(t, 10*time.Second, "3 pods", count(3))
	for _, p := range c.podsOf(rs) {
		if !strings.HasPrefix(p.Metadata.Name, "web-") || p.Metadata.Labels["app"] != "web" || podSpec(p).Image != "web" {
			t.Fatalf("pod %s: %+v %s", p.Metadata.Name, p.Metadata, p.Spec)
		}
	}

	// A deleted pod is replaced (under a new name).
	gone := c.podsOf(rs)[0]
	if err := c.admin.Delete(ctx, podsRes, "default", gone.Metadata.Name, ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "replacement", func() bool {
		ps := c.podsOf(rs)
		return len(ps) == 3 && !strings.Contains(strings.Join(names(ps), " "), gone.Metadata.Name)
	})

	// A failed pod is replaced too.
	failed := c.podsOf(rs)[0].Metadata.Name
	c.setPod(failed, api.PodStatus{Phase: api.PodFailed})
	eventually(t, 10*time.Second, "failed pod replaced", func() bool {
		ps := c.podsOf(rs)
		return len(ps) == 3 && !strings.Contains(strings.Join(names(ps), " "), failed)
	})

	c.scale(rsRes, "web", 5)
	eventually(t, 10*time.Second, "5 pods", count(5))
	c.scale(rsRes, "web", 1)
	eventually(t, 10*time.Second, "1 pod", count(1))

	// Status: counts and the generation it reflects.
	c.setPod(c.podsOf(rs)[0].Metadata.Name, api.PodStatus{Phase: api.PodRunning, Ready: true})
	eventually(t, 10*time.Second, "status", func() bool {
		o, _ := c.admin.Get(ctx, rsRes, "default", "web")
		st, _ := api.Decode[api.ReplicaSetStatus](o.Status)
		return st.Replicas == 1 && st.ReadyReplicas == 1 && st.ObservedGeneration == o.Metadata.Generation && o.Metadata.Generation == 3
	})
}

func TestScaleDownRemovesTheLeastUsefulFirst(t *testing.T) {
	at := func(name, ts, node string, readyNow bool) *api.Object {
		st := api.PodStatus{Phase: api.PodPending}
		if readyNow {
			st = api.PodStatus{Phase: api.PodRunning, Ready: true}
		}
		return &api.Object{Metadata: api.Meta{Name: name, CreationTimestamp: ts},
			Spec: api.Encode(api.PodSpec{Image: "i", NodeName: node}), Status: api.Encode(st)}
	}
	pods := []*api.Object{
		at("ready-old", "2026-01-01T00:00:00Z", "n", true),
		at("ready-new", "2026-01-02T00:00:00Z", "n", true),
		at("bound-unready", "2026-01-01T00:00:00Z", "n", false),
		at("unbound", "2026-01-01T00:00:00Z", "", false),
	}
	sort.SliceStable(pods, func(i, j int) bool { return deleteFirst(pods[i], pods[j]) })
	if got := strings.Join(names2(pods), " "); got != "unbound bound-unready ready-new ready-old" {
		t.Fatalf("order: %s", got)
	}
}

func names2(pods []*api.Object) []string {
	var out []string
	for _, p := range pods {
		out = append(out, p.Metadata.Name)
	}
	return out
}

func TestDeletingAnOwnerDeletesItsPods(t *testing.T) {
	c := newCluster(t)
	rs := c.create(rsRes, "web", rsSpec(2))
	bare := c.create(podsRes, "bare", api.PodSpec{Image: "i"})
	c.start(nil)
	eventually(t, 10*time.Second, "2 pods", func() bool { return len(c.podsOf(rs)) == 2 })
	if err := c.admin.Delete(ctx, rsRes, "default", "web", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "pods collected", func() bool { return len(c.podsOf(rs)) == 0 })
	if _, err := c.admin.Get(ctx, podsRes, "default", bare.Metadata.Name); err != nil {
		t.Fatalf("a pod with no owner was collected: %v", err)
	}
}

// A copy that has not seen an owner yet must not make its pods orphans:
// the owner is read again before anything is deleted.
func TestGarbageCollectionReadsTheOwnerAgain(t *testing.T) {
	c := newCluster(t)
	rs := c.create(rsRes, "web", rsSpec(2))
	c.start(nil)
	eventually(t, 10*time.Second, "2 pods", func() bool { return len(c.podsOf(rs)) == 2 })
	// A second manager whose replica set copy is empty: it has listed
	// the pods but not the replica sets.
	blind := c.manager(nil)
	if _, err := blind.pods.Sync(ctx, 0); err != nil {
		t.Fatal(err)
	}
	if err := blind.collectGarbage(ctx); err != nil {
		t.Fatal(err)
	}
	if got := len(c.podsOf(rs)); got != 2 || blind.Deleted.Load() != 0 {
		t.Fatalf("%d pods left, %d deleted on a stale copy", got, blind.Deleted.Load())
	}
}

func ssSpec(replicas int) api.StatefulSetSpec {
	return api.StatefulSetSpec{Replicas: replicas, VolumeMount: "/data",
		Template: api.PodTemplate{Labels: map[string]string{"app": "db"}, Spec: api.PodSpec{Image: "loopdb"}}}
}

func TestStatefulSetOrderedPinnedWithVolumes(t *testing.T) {
	c := newCluster(t)
	fresh := time.Now().Add(time.Hour)
	c.node("n1", fresh)
	c.node("n2", fresh)
	ss := c.create(ssRes, "db", ssSpec(3))
	c.start(nil)

	have := func(want ...string) func() bool {
		return func() bool { return strings.Join(names(c.podsOf(ss)), " ") == strings.Join(want, " ") }
	}
	eventually(t, 10*time.Second, "db-0 alone", have("db-0"))
	time.Sleep(300 * time.Millisecond)
	if !have("db-0")() {
		t.Fatalf("db-1 created before db-0 was ready: %v", names(c.podsOf(ss)))
	}
	p0, _ := c.admin.Get(ctx, podsRes, "default", "db-0")
	if vs := podSpec(p0).Volumes; len(vs) != 1 || vs[0].Name != "data-db-0" || vs[0].MountPath != "/data" {
		t.Fatalf("db-0 volumes: %+v", vs)
	}
	c.bind("db-0", "n1")
	c.setPod("db-0", api.PodStatus{Phase: api.PodRunning, Ready: true})
	eventually(t, 10*time.Second, "db-1", have("db-0", "db-1"))
	c.bind("db-1", "n2")
	c.setPod("db-1", api.PodStatus{Phase: api.PodRunning}) // running, not ready
	time.Sleep(300 * time.Millisecond)
	if !have("db-0", "db-1")() {
		t.Fatal("db-2 created while db-1 is not ready")
	}
	c.setPod("db-1", api.PodStatus{Phase: api.PodRunning, Ready: true})
	eventually(t, 10*time.Second, "db-2", have("db-0", "db-1", "db-2"))

	// Pins: each ordinal stays on the node its volume is on.
	eventually(t, 10*time.Second, "pins recorded", func() bool {
		o, _ := c.admin.Get(ctx, ssRes, "default", "db")
		st, _ := api.Decode[api.StatefulSetStatus](o.Status)
		return st.Nodes["0"] == "n1" && st.Nodes["1"] == "n2" && st.Replicas == 3 && st.ReadyReplicas == 2
	})
	if err := c.admin.Delete(ctx, podsRes, "default", "db-0", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "db-0 again", func() bool {
		p, err := c.admin.Get(ctx, podsRes, "default", "db-0")
		return err == nil && p.Metadata.UID != p0.Metadata.UID
	})
	again, _ := c.admin.Get(ctx, podsRes, "default", "db-0")
	spec := podSpec(again)
	if spec.NodeSelector[api.NodeNameKey] != "n1" || spec.Volumes[0].Name != "data-db-0" {
		t.Fatalf("new db-0: selector %v volumes %v", spec.NodeSelector, spec.Volumes)
	}
	// The pin holds at bind time: n2 is refused, n1 accepted.
	if _, err := c.admin.Bind(ctx, "default", "db-0", "n2"); client.Code(err) != 409 {
		t.Fatalf("bind pinned db-0 to n2: %v", err)
	}
	c.bind("db-0", "n1")

	// Scale down: highest ordinal first; db-1 never goes while db-2 is
	// still there.
	c.scale(ssRes, "db", 1)
	eventually(t, 10*time.Second, "only db-0 left", func() bool {
		got := strings.Join(names(c.podsOf(ss)), " ")
		if got == "db-0 db-2" {
			t.Fatal("db-1 was removed before db-2")
		}
		return got == "db-0"
	})

	// A finished db-0 is deleted and made again: same name, same pin.
	before, _ := c.admin.Get(ctx, podsRes, "default", "db-0")
	c.setPod("db-0", api.PodStatus{Phase: api.PodFailed})
	eventually(t, 10*time.Second, "failed db-0 replaced", func() bool {
		p, err := c.admin.Get(ctx, podsRes, "default", "db-0")
		return err == nil && p.Metadata.UID != before.Metadata.UID && podSpec(p).NodeSelector[api.NodeNameKey] == "n1"
	})
}

func TestNodeLifecycle(t *testing.T) {
	c := newCluster(t)
	now := time.Now()
	c.node("alive", now.Add(time.Hour)) // heartbeat far ahead: stays fresh
	c.node("lost", now)
	rs := c.create(rsRes, "web", rsSpec(1))
	ss := c.create(ssRes, "db", ssSpec(1))
	c.create(podsRes, "bare", api.PodSpec{Image: "i"})
	c.create(podsRes, "stay", api.PodSpec{Image: "i"})
	c.bind("stay", "alive")
	m := c.start(func(cfg *Config) { cfg.LeaseGrace = time.Second; cfg.EvictAfter = time.Second })
	eventually(t, 10*time.Second, "pods created", func() bool { return len(c.podsOf(rs)) == 1 && len(c.podsOf(ss)) == 1 })
	web := c.podsOf(rs)[0].Metadata.Name
	for _, name := range []string{web, "db-0", "bare"} {
		c.bind(name, "lost")
	}

	eventually(t, 10*time.Second, "lost is NotReady", func() bool {
		st := c.nodeStatus("lost")
		return !st.Ready && st.NotReadySince != "" && strings.Contains(st.Message, "lease expired")
	})
	if !c.nodeStatus("alive").Ready {
		t.Fatal("a node with a fresh lease was marked NotReady")
	}
	eventually(t, 10*time.Second, "evicted", func() bool {
		_, errBare := c.admin.Get(ctx, podsRes, "default", "bare")
		_, errWeb := c.admin.Get(ctx, podsRes, "default", web)
		return client.Code(errBare) == 404 && client.Code(errWeb) == 404
	})
	// The replica set's pod is replaced (unbound: the scheduler would put
	// it on "alive"); the stateful set's pod stays where its data is.
	eventually(t, 10*time.Second, "web replaced", func() bool { return len(c.podsOf(rs)) == 1 })
	db, err := c.admin.Get(ctx, podsRes, "default", "db-0")
	if err != nil || podSpec(db).NodeName != "lost" {
		t.Fatalf("db-0 was moved: %v %v", err, db)
	}
	if _, err := c.admin.Get(ctx, podsRes, "default", "stay"); err != nil {
		t.Fatalf("a pod on a healthy node was evicted: %v", err)
	}
	if m.Evicted.Load() != 2 {
		t.Fatalf("%d evicted, want 2", m.Evicted.Load())
	}

	// The agent comes back: its renewal makes the node Ready, which the
	// controller leaves alone.
	n, _ := c.admin.Get(ctx, nodesRes, "", "lost")
	n.Status = api.Encode(api.NodeStatus{Capacity: api.Amounts{MilliCPU: 1000}, Ready: true, HeartbeatTime: time.Now().Add(time.Hour).UTC().Format(time.RFC3339Nano)})
	if _, err := c.admin.UpdateStatus(ctx, nodesRes, n); err != nil {
		t.Fatal(err)
	}
	time.Sleep(300 * time.Millisecond)
	if st := c.nodeStatus("lost"); !st.Ready || st.NotReadySince != "" {
		t.Fatalf("after renewal: %+v", st)
	}
}

// Eviction reads the node again: a node that came back is not evicted on
// the strength of an old copy.
func TestEvictionReadsTheNodeAgain(t *testing.T) {
	c := newCluster(t)
	c.node("n", time.Now())
	c.create(podsRes, "bare", api.PodSpec{Image: "i"})
	c.bind("bare", "n")
	m := c.manager(func(cfg *Config) { cfg.LeaseGrace = time.Millisecond; cfg.EvictAfter = time.Millisecond })
	if _, err := m.sync(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m.nodeLifecycle(ctx); err != nil { // marks it NotReady
		t.Fatal(err)
	}
	time.Sleep(10 * time.Millisecond)
	if _, err := m.sync(ctx); err != nil {
		t.Fatal(err)
	}
	// The agent renews; the manager's copy still says NotReady.
	n, _ := c.admin.Get(ctx, nodesRes, "", "n")
	n.Status = api.Encode(api.NodeStatus{Ready: true, HeartbeatTime: time.Now().Add(time.Hour).UTC().Format(time.RFC3339Nano)})
	if _, err := c.admin.UpdateStatus(ctx, nodesRes, n); err != nil {
		t.Fatal(err)
	}
	if err := m.nodeLifecycle(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := c.admin.Get(ctx, podsRes, "default", "bare"); err != nil {
		t.Fatalf("evicted from a node that came back: %v", err)
	}
}

// The controller's rights are enough for all of the above and no more:
// it cannot touch secrets or bind (TestControllerRights checks the table;
// this checks the real round trip for one refusal).
func TestControllerCannotReadSecrets(t *testing.T) {
	c := newCluster(t)
	secrets, _ := api.ResourceByPlural("secrets")
	if _, err := c.ctl.List(ctx, secrets, "default"); client.Code(err) != 403 {
		t.Fatalf("controller lists secrets: %v", err)
	}
}

// A replica set deleted and made again under the same name is a new
// owner (a new uid): the old one's pods are orphans all the same.
func TestGarbageCollectionGoesByUID(t *testing.T) {
	c := newCluster(t)
	old := c.create(rsRes, "web", rsSpec(2))
	m := c.manager(nil)
	if _, err := m.sync(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m.Round(ctx); err != nil {
		t.Fatal(err)
	}
	if got := len(c.podsOf(old)); got != 2 {
		t.Fatalf("%d pods", got)
	}
	if err := c.admin.Delete(ctx, rsRes, "default", "web", ""); err != nil {
		t.Fatal(err)
	}
	c.create(rsRes, "web", rsSpec(0))
	blind := c.manager(nil) // has seen the pods, not the new replica set
	if _, err := blind.pods.Sync(ctx, 0); err != nil {
		t.Fatal(err)
	}
	if err := blind.collectGarbage(ctx); err != nil {
		t.Fatal(err)
	}
	if got := len(c.podsOf(old)); got != 0 || blind.Deleted.Load() != 2 {
		t.Fatalf("%d pods of the old owner left, %d deleted", got, blind.Deleted.Load())
	}
}

// deletePod deletes the version it saw: a pod changed since is left for
// the next round to judge again.
func TestDeleteNeedsTheVersionItSaw(t *testing.T) {
	c := newCluster(t)
	c.create(podsRes, "p", api.PodSpec{Image: "i"})
	m := c.manager(nil)
	if _, err := m.sync(ctx); err != nil {
		t.Fatal(err)
	}
	var stale *api.Object
	for _, p := range m.pods.Items() {
		stale = p
	}
	c.setPod("p", api.PodStatus{Phase: api.PodRunning})
	if err := m.deletePod(ctx, stale, "test"); err != nil {
		t.Fatal(err)
	}
	if _, err := c.admin.Get(ctx, podsRes, "default", "p"); err != nil || m.Deleted.Load() != 0 {
		t.Fatalf("a pod that changed was deleted: %v, %d deletes", err, m.Deleted.Load())
	}
}

func TestOrdinal(t *testing.T) {
	for pod, want := range map[string]int{"db-0": 0, "db-12": 12, "db-01": -1, "db-": -1, "db--1": -1, "db-x": -1, "dbx-0": -1, "db": -1, "db-0-1": -1} {
		n, ok := ordinal("db", pod)
		if !ok {
			n = -1
		}
		if n != want {
			t.Errorf("ordinal(db, %s) = %d %v, want %d", pod, n, ok, want)
		}
	}
}

// NotReady is not lost: until EvictAfter has passed, the pods stay (a
// node that misses a few heartbeats must not lose its work).
func TestNotReadyIsNotEvictedBeforeItsTime(t *testing.T) {
	c := newCluster(t)
	c.node("n", time.Now())
	c.create(podsRes, "bare", api.PodSpec{Image: "i"})
	c.bind("bare", "n")
	m := c.manager(func(cfg *Config) { cfg.LeaseGrace = time.Millisecond; cfg.EvictAfter = time.Hour })
	time.Sleep(10 * time.Millisecond)
	for range 3 {
		if _, err := m.sync(ctx); err != nil {
			t.Fatal(err)
		}
		if err := m.nodeLifecycle(ctx); err != nil {
			t.Fatal(err)
		}
	}
	if st := c.nodeStatus("n"); st.Ready {
		t.Fatal("node still Ready")
	}
	if _, err := c.admin.Get(ctx, podsRes, "default", "bare"); err != nil || m.Evicted.Load() != 0 {
		t.Fatalf("evicted before evict-after: %v, %d", err, m.Evicted.Load())
	}
}

var (
	svcRes2 = svcRes
	epRes2  = epRes
)

func (c *cluster) endpointsOf(name string) ([]string, *api.Object) {
	c.t.Helper()
	o, err := c.admin.Get(ctx, epRes2, "default", name)
	if client.Code(err) == 404 {
		return nil, nil
	}
	if err != nil {
		c.t.Fatal(err)
	}
	spec, _ := api.Decode[api.EndpointsSpec](o.Spec)
	var out []string
	for _, a := range spec.Addresses {
		out = append(out, fmt.Sprintf("%s=%s:%d@%s", a.Pod, a.IP, a.Port, a.Node))
	}
	return out, o
}

func TestEndpointsFollowReadyPods(t *testing.T) {
	c := newCluster(t)
	c.node("n1", time.Now().Add(time.Hour))
	svc := c.create(svcRes2, "web", api.ServiceSpec{Selector: map[string]string{"app": "web"}, Port: 80, TargetPort: 8080})
	labelled := func(name string, labels map[string]string) {
		if _, err := c.admin.Create(ctx, podsRes, "default", &api.Object{Metadata: api.Meta{Name: name, Labels: labels}, Spec: api.Encode(api.PodSpec{Image: "i"})}); err != nil {
			t.Fatal(err)
		}
	}
	web := map[string]string{"app": "web", "tier": "front"}
	labelled("a", web)
	labelled("b", web)
	labelled("unbound", web)
	labelled("other", map[string]string{"app": "db"})
	if _, err := c.admin.Create(ctx, podsRes, "elsewhere", &api.Object{Metadata: api.Meta{Name: "x", Labels: web}, Spec: api.Encode(api.PodSpec{Image: "i"})}); err != nil {
		t.Fatal(err)
	}
	// Bound, Ready, with an IP: everything but the namespace.
	if _, err := c.admin.Bind(ctx, "elsewhere", "x", "n1"); err != nil {
		t.Fatal(err)
	}
	if x, err := c.admin.Get(ctx, podsRes, "elsewhere", "x"); err != nil {
		t.Fatal(err)
	} else {
		x.Status = api.Encode(api.PodStatus{Phase: api.PodRunning, Ready: true, PodIP: "10.88.0.8"})
		if _, err := c.admin.UpdateStatus(ctx, podsRes, x); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range []string{"a", "b", "other"} {
		c.bind(name, "n1")
	}
	up := func(name, ip string) { c.setPod(name, api.PodStatus{Phase: api.PodRunning, Ready: true, PodIP: ip}) }
	up("a", "10.88.0.2")
	up("b", "10.88.0.3")
	up("other", "10.88.0.4")
	c.setPod("unbound", api.PodStatus{Phase: api.PodRunning, Ready: true, PodIP: "10.88.0.9"}) // not bound: never counts
	c.start(nil)

	want := func(addrs ...string) func() bool {
		return func() bool {
			got, _ := c.endpointsOf("web")
			return strings.Join(got, " ") == strings.Join(addrs, " ")
		}
	}
	eventually(t, 10*time.Second, "a and b", want("a=10.88.0.2:8080@n1", "b=10.88.0.3:8080@n1"))
	// No targetPort: the pods' port is the service's.
	c.create(svcRes2, "plain", api.ServiceSpec{Selector: map[string]string{"app": "web"}, Port: 81})
	eventually(t, 10*time.Second, "plain on port 81", func() bool {
		got, _ := c.endpointsOf("plain")
		return strings.Join(got, " ") == "a=10.88.0.2:81@n1 b=10.88.0.3:81@n1"
	})
	_, ep := c.endpointsOf("web")
	if r := controllerOf(ep); r == nil || r.UID != svc.Metadata.UID || r.Kind != "Service" {
		t.Fatalf("owner %+v", ep.Metadata.OwnerReferences)
	}

	// Not Ready, then back; no IP; finished.
	c.setPod("b", api.PodStatus{Phase: api.PodRunning, Ready: false, PodIP: "10.88.0.3"})
	eventually(t, 10*time.Second, "b not ready", want("a=10.88.0.2:8080@n1"))
	up("b", "10.88.0.3")
	eventually(t, 10*time.Second, "b ready again", want("a=10.88.0.2:8080@n1", "b=10.88.0.3:8080@n1"))
	c.setPod("a", api.PodStatus{Phase: api.PodRunning, Ready: true})
	eventually(t, 10*time.Second, "a without an IP", want("b=10.88.0.3:8080@n1"))
	c.setPod("b", api.PodStatus{Phase: api.PodSucceeded, Ready: true, PodIP: "10.88.0.3"})
	eventually(t, 10*time.Second, "b finished", want())
	if got, ep := c.endpointsOf("web"); ep == nil || len(got) != 0 {
		t.Fatalf("an empty service keeps an empty endpoints object: %v %v", got, ep)
	}

	// The service goes: so do its endpoints. Made again under the same
	// name: new endpoints, owned by the new uid.
	if err := c.admin.Delete(ctx, svcRes2, "default", "web", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "endpoints collected", func() bool { _, ep := c.endpointsOf("web"); return ep == nil })
	up("a", "10.88.0.2")
	again := c.create(svcRes2, "web", api.ServiceSpec{Selector: map[string]string{"tier": "front"}, Port: 80, TargetPort: 8080})
	eventually(t, 10*time.Second, "new endpoints", func() bool {
		got, ep := c.endpointsOf("web")
		return ep != nil && controllerOf(ep).UID == again.Metadata.UID && strings.Join(got, " ") == "a=10.88.0.2:8080@n1"
	})
}

// Endpoints left by an older service of the same name (the controller was
// down while it was deleted and made again) are taken over, not left with
// the old owner.
func TestEndpointsOfAnOlderServiceAreTakenOver(t *testing.T) {
	c := newCluster(t)
	svc := c.create(svcRes2, "web", api.ServiceSpec{Selector: map[string]string{"app": "web"}, Port: 80})
	// Exactly what the new service wants (no pods), only the owner is old:
	// the owner alone must be reason enough to write.
	old, err := c.admin.Create(ctx, epRes2, "default", &api.Object{Metadata: api.Meta{Name: "web",
		OwnerReferences: []api.OwnerReference{{Kind: "Service", Name: "web", UID: "00000000-0000-4000-8000-000000000000", Controller: true}}},
		Spec: api.Encode(api.EndpointsSpec{Addresses: []api.EndpointAddress{}})})
	if err != nil {
		t.Fatal(err)
	}
	c.start(nil)
	eventually(t, 10*time.Second, "taken over", func() bool {
		got, ep := c.endpointsOf("web")
		return ep != nil && controllerOf(ep).UID == svc.Metadata.UID && len(got) == 0
	})
	// Taken over means rewritten in place, not deleted and made again.
	if _, ep := c.endpointsOf("web"); ep.Metadata.UID != old.Metadata.UID {
		t.Fatal("the old endpoints were deleted and made again")
	}
}
