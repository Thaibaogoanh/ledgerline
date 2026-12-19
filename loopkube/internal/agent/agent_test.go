package agent

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

// fakeRuntime runs no processes. A pod's command says what its container
// does: ["exit", CODE, DURATION] stops with CODE after DURATION, ["oom",
// DURATION] is OOM-killed, anything else runs until removed.
type fakeRuntime struct {
	mu         sync.Mutex
	containers map[string]*fakeContainer
	starts     map[string][]time.Time // by container id
	removes    map[string]int
	execs      map[string]int
	mounts     map[string][]Mount // by container id, at its last start
	hostnames  map[string]string
	failStart  bool
	failRemove bool
}

type fakeContainer struct {
	Container
	cmd   []string
	began time.Time // exact; StartedAt is in whole seconds, like loopbox's
}

func newFake() *fakeRuntime {
	return &fakeRuntime{containers: map[string]*fakeContainer{}, starts: map[string][]time.Time{}, removes: map[string]int{}, execs: map[string]int{}, mounts: map[string][]Mount{}, hostnames: map[string]string{}}
}

func (f *fakeRuntime) List(ctx context.Context) ([]Container, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []Container
	for _, c := range f.containers {
		if c.Running && len(c.cmd) >= 2 && (c.cmd[0] == "exit" || c.cmd[0] == "oom") {
			after, _ := time.ParseDuration(c.cmd[len(c.cmd)-1])
			if time.Since(c.began) >= after {
				c.Running, c.Exited, c.FinishedAt = false, true, time.Now()
				if c.cmd[0] == "oom" {
					c.ExitCode, c.OOMKilled = 137, true
				} else {
					c.ExitCode, _ = strconv.Atoi(c.cmd[1])
				}
			}
		}
		out = append(out, c.Container)
	}
	return out, nil
}

func (f *fakeRuntime) Start(ctx context.Context, id string, spec *api.PodSpec, opts StartOptions) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failStart {
		return fmt.Errorf("image %s not found", spec.Image)
	}
	if _, ok := f.containers[id]; ok {
		panic("Start of a container that exists: " + id) // the agent must never do this
	}
	// Seconds, as loopbox reports them.
	now := time.Now()
	f.containers[id] = &fakeContainer{Container{ID: id, Running: true, IP: "127.0.0.1", StartedAt: now.Truncate(time.Second)}, spec.Command, now}
	f.starts[id] = append(f.starts[id], time.Now())
	f.mounts[id] = opts.Mounts
	f.hostnames[id] = opts.Hostname
	return nil
}

func (f *fakeRuntime) Remove(ctx context.Context, id string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failRemove {
		return fmt.Errorf("remove %s: device busy", id)
	}
	if _, ok := f.containers[id]; ok {
		f.removes[id]++
	}
	delete(f.containers, id)
	return nil
}

func (f *fakeRuntime) Exec(ctx context.Context, id string, cmd []string) (int, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	switch {
	case len(cmd) == 1 && cmd[0] == "true":
		return 0, nil
	case len(cmd) == 1 && cmd[0] == "flaky": // fails every other time
		f.execs[id]++
		return f.execs[id] % 2, nil
	}
	return 1, nil
}

func (f *fakeRuntime) startsOf(id string) []time.Time {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]time.Time(nil), f.starts[id]...)
}

func (f *fakeRuntime) has(id string) bool {
	f.mu.Lock()
	defer f.mu.Unlock()
	_, ok := f.containers[id]
	return ok
}

// cluster is a loopdb, an API server with tokens, and clients.
type cluster struct {
	t     *testing.T
	url   string
	admin *client.Client
}

var (
	dbAdmin = testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	dbKube  = testdb.User{Name: "kube", Password: "kube-pw"}
)

func hash(token string) string {
	h := sha256.Sum256([]byte(token))
	return hex.EncodeToString(h[:])
}

func newCluster(t *testing.T) *cluster {
	t.Helper()
	db := testdb.Start(t, dbAdmin, dbKube)
	ctx := context.Background()
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: dbAdmin.Name, Password: dbAdmin.Password}, dbKube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: dbKube.Name, Password: dbKube.Password}})
	t.Cleanup(st.Close)
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf(
		"# test tokens\n%s admin\n%s node:node-a\n%s node:node-b\n", hash("admin-token"), hash("token-a"), hash("token-b"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	return &cluster{t: t, url: ts.URL, admin: client.New(ts.URL, "admin-token")}
}

func (c *cluster) startAgent(node string, rt Runtime, tweak func(*Config)) context.CancelFunc {
	c.t.Helper()
	token := map[string]string{"node-a": "token-a", "node-b": "token-b"}[node]
	cfg := Config{
		Node: node, Client: client.New(c.url, token), Runtime: rt,
		Capacity:  api.Amounts{MilliCPU: 4000, MemoryBytes: 8 << 30, Pids: 1000},
		Heartbeat: 100 * time.Millisecond, Resync: 50 * time.Millisecond,
		BackoffBase: 200 * time.Millisecond, BackoffMax: 1600 * time.Millisecond, BackoffReset: time.Hour,
		ProbeUnit: 50 * time.Millisecond,
		Log:       log.New(io.Discard, "", 0),
		// Never the real /run; secrets go to a plain temp dir here.
		PodRoot: c.t.TempDir(), PodRootCheck: func(string) error { return nil },
	}
	if testing.Verbose() {
		cfg.Log = log.New(testWriter{c.t}, node+": ", log.Lmicroseconds)
	}
	if tweak != nil {
		tweak(&cfg)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { New(cfg).Run(ctx); close(done) }()
	stop := func() { cancel(); <-done }
	c.t.Cleanup(stop)
	return stop
}

type testWriter struct{ t *testing.T }

func (w testWriter) Write(b []byte) (int, error) {
	w.t.Log(strings.TrimSpace(string(b)))
	return len(b), nil
}

func (c *cluster) pod(name, node string, spec string) *api.Object {
	c.t.Helper()
	m := map[string]any{"image": "busybox"}
	if spec != "" {
		if err := json.Unmarshal([]byte(spec), &m); err != nil {
			c.t.Fatal(err)
		}
	}
	if node != "" {
		m["nodeName"] = node
	}
	o, err := c.admin.Create(context.Background(), podsRes, "default", &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(m)})
	if err != nil {
		c.t.Fatal(err)
	}
	return o
}

func (c *cluster) status(name string) api.PodStatus {
	c.t.Helper()
	o, err := c.admin.Get(context.Background(), podsRes, "default", name)
	if err != nil {
		c.t.Fatal(err)
	}
	st, _ := api.Decode[api.PodStatus](o.Status)
	return st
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

func TestRegistersAndRenewsItsLease(t *testing.T) {
	c := newCluster(t)
	c.startAgent("node-a", newFake(), func(cfg *Config) { cfg.Labels = map[string]string{"disk": "ssd"} })
	var first time.Time
	eventually(t, 5*time.Second, "node registered", func() bool {
		n, err := c.admin.Get(context.Background(), nodesRes, "", "node-a")
		if err != nil {
			return false
		}
		st, _ := api.Decode[api.NodeStatus](n.Status)
		first, _ = time.Parse(time.RFC3339Nano, st.HeartbeatTime)
		return st.Ready && st.Capacity.MilliCPU == 4000 && !first.IsZero() && n.Metadata.Labels["disk"] == "ssd"
	})
	eventually(t, 5*time.Second, "lease renewed", func() bool {
		n, _ := c.admin.Get(context.Background(), nodesRes, "", "node-a")
		st, _ := api.Decode[api.NodeStatus](n.Status)
		later, _ := time.Parse(time.RFC3339Nano, st.HeartbeatTime)
		return later.After(first)
	})
}

func TestRunsOnlyPodsBoundToItsNode(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, nil)
	mine := c.pod("mine", "node-a", "")
	other := c.pod("other", "node-b", "")
	unbound := c.pod("unbound", "", "")
	eventually(t, 5*time.Second, "pod running", func() bool {
		return c.status("mine").Phase == api.PodRunning && rt.has(ContainerID(mine.Metadata.UID))
	})
	time.Sleep(300 * time.Millisecond)
	if rt.has(ContainerID(other.Metadata.UID)) || rt.has(ContainerID(unbound.Metadata.UID)) {
		t.Fatal("started a pod of another node, or an unbound one")
	}
	st := c.status("mine")
	if st.PodIP != "127.0.0.1" || !st.Ready || st.RestartCount != 0 {
		t.Fatalf("status: %+v", st)
	}

	// Deleting the pod removes its container.
	if err := c.admin.Delete(context.Background(), podsRes, "default", "mine", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 5*time.Second, "container removed", func() bool { return !rt.has(ContainerID(mine.Metadata.UID)) })
}

// The plan's evidence: a dying container is restarted with a backoff that
// doubles and stops at the cap: here 200, 400, 800, 1600, 1600 ms.
func TestRestartBackoffDoublesUpToTheCap(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, nil)
	p := c.pod("crashy", "node-a", `{"command":["exit","1","0s"]}`)
	id := ContainerID(p.Metadata.UID)
	sawBackOff := false
	eventually(t, 20*time.Second, "6 starts", func() bool {
		if c.status("crashy").Reason == "CrashLoopBackOff" {
			sawBackOff = true
		}
		return len(rt.startsOf(id)) >= 6
	})
	starts := rt.startsOf(id)
	want := []time.Duration{200, 400, 800, 1600, 1600}
	for i, w := range want {
		gap := starts[i+1].Sub(starts[i])
		w *= time.Millisecond
		// Never early; late by at most a few reconciles.
		if gap < w || gap > w+800*time.Millisecond {
			t.Errorf("gap %d: %v, want %v (+ at most 800 ms)", i+1, gap.Round(time.Millisecond), w)
		}
	}
	if !sawBackOff {
		t.Error("status never said CrashLoopBackOff")
	}
	eventually(t, 5*time.Second, "restart count", func() bool {
		st := c.status("crashy")
		return st.RestartCount >= 5 && st.LastExitCode != nil && *st.LastExitCode == 1
	})
}

func TestALongRunResetsTheBackoff(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, func(cfg *Config) { cfg.BackoffReset = 300 * time.Millisecond })
	p := c.pod("steady", "node-a", `{"command":["exit","1","400ms"]}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 20*time.Second, "5 starts", func() bool { return len(rt.startsOf(id)) >= 5 })
	starts := rt.startsOf(id)
	for i := 1; i < len(starts); i++ {
		// 400 ms run + 200 ms base backoff each time: never 400 or 800.
		if gap := starts[i].Sub(starts[i-1]); gap > 1100*time.Millisecond {
			t.Errorf("gap %d: %v: the backoff grew although every run was long", i, gap.Round(time.Millisecond))
		}
	}
}

func TestRestartPolicies(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, nil)
	never := c.pod("never", "node-a", `{"restartPolicy":"Never","command":["exit","3","0s"]}`)
	ok := c.pod("onfailure-ok", "node-a", `{"restartPolicy":"OnFailure","command":["exit","0","0s"]}`)
	bad := c.pod("onfailure-bad", "node-a", `{"restartPolicy":"OnFailure","command":["exit","2","0s"]}`)
	c.pod("oom", "node-a", `{"command":["oom","0s"]}`)
	eventually(t, 10*time.Second, "terminal phases", func() bool {
		return c.status("never").Phase == api.PodFailed && c.status("onfailure-ok").Phase == api.PodSucceeded
	})
	eventually(t, 10*time.Second, "OnFailure restarts a failure", func() bool { return len(rt.startsOf(ContainerID(bad.Metadata.UID))) >= 2 })
	eventually(t, 10*time.Second, "OOM reported", func() bool {
		st := c.status("oom")
		return strings.Contains(st.Message, "OOMKilled") && st.RestartCount >= 1
	})
	time.Sleep(500 * time.Millisecond)
	for _, p := range []*api.Object{never, ok} {
		if n := len(rt.startsOf(ContainerID(p.Metadata.UID))); n != 1 {
			t.Errorf("%s started %d times", p.Metadata.Name, n)
		}
	}
	if st := c.status("never"); st.LastExitCode == nil || *st.LastExitCode != 3 || st.Reason != "Error" {
		t.Errorf("never: %+v", st)
	}
}

func TestStartErrorsBackOffToo(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	rt.failStart = true
	c.startAgent("node-a", rt, nil)
	c.pod("noimage", "node-a", "")
	eventually(t, 5*time.Second, "start error reported", func() bool {
		st := c.status("noimage")
		return st.Reason == "CrashLoopBackOff" && strings.Contains(st.Message, "not found")
	})
	rt.mu.Lock()
	rt.failStart = false
	rt.mu.Unlock()
	eventually(t, 10*time.Second, "running once the image exists", func() bool { return c.status("noimage").Phase == api.PodRunning })
}

// The plan's evidence: kill the agent, the containers keep running; a new
// agent adopts them and starts nothing twice.
func TestANewAgentAdoptsRunningContainers(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	stop := c.startAgent("node-a", rt, nil)
	var pods []*api.Object
	for i := range 5 {
		pods = append(pods, c.pod(fmt.Sprintf("p%d", i), "node-a", ""))
	}
	eventually(t, 5*time.Second, "all running", func() bool {
		for i := range pods {
			if c.status(fmt.Sprintf("p%d", i)).Phase != api.PodRunning {
				return false
			}
		}
		return true
	})
	before := c.status("p0")
	stop() // the agent is gone; the fake runtime, like loopbox, keeps the containers

	c.startAgent("node-a", rt, nil)
	c.pod("after", "node-a", "") // proves the new agent works
	eventually(t, 5*time.Second, "new pod running", func() bool { return c.status("after").Phase == api.PodRunning })
	time.Sleep(300 * time.Millisecond)
	for _, p := range pods {
		id := ContainerID(p.Metadata.UID)
		if n := len(rt.startsOf(id)); n != 1 || !rt.has(id) {
			t.Fatalf("%s: %d starts, exists %v", p.Metadata.Name, n, rt.has(id))
		}
	}
	if after := c.status("p0"); after.StartedAt != before.StartedAt || after.RestartCount != 0 {
		t.Fatalf("adopted status changed: %+v then %+v", before, after)
	}
}

// A backoff in progress survives the agent: it is in the pod's status.
func TestBackoffSurvivesAnAgentRestart(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	slow := func(cfg *Config) { cfg.BackoffBase, cfg.BackoffMax = 2*time.Second, 2*time.Second }
	stop := c.startAgent("node-a", rt, slow)
	p := c.pod("crashy", "node-a", `{"command":["exit","1","0s"]}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "backing off", func() bool { return c.status("crashy").NextRestartAt != "" })
	next, _ := time.Parse(time.RFC3339Nano, c.status("crashy").NextRestartAt)
	stop()
	c.startAgent("node-a", rt, slow)
	eventually(t, 10*time.Second, "second start", func() bool { return len(rt.startsOf(id)) >= 2 })
	if started := rt.startsOf(id)[1]; started.Before(next) {
		t.Fatalf("the new agent started at %v, before the backoff ended at %v", started, next)
	}
	// The restart count carries on from the status: the second crash is
	// restart 2, not 1.
	eventually(t, 10*time.Second, "restart count 2", func() bool { return c.status("crashy").RestartCount == 2 })
}

func TestProbes(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, nil)
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			conn.Close()
		}
	}()
	port := ln.Addr().(*net.TCPAddr).Port
	probe := fmt.Sprintf(`{"tcpPort":%d,"periodSeconds":1,"failureThreshold":2}`, port)
	p := c.pod("web", "node-a", fmt.Sprintf(`{"readinessProbe":%s,"livenessProbe":%s}`, probe, probe))
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "ready", func() bool { return c.status("web").Ready })

	// The port closes: not ready, then killed and restarted.
	ln.Close()
	eventually(t, 5*time.Second, "liveness restart", func() bool { return len(rt.startsOf(id)) >= 2 })
	st := c.status("web")
	if st.Ready {
		t.Fatalf("ready although the port is closed: %+v", st)
	}
	if st.RestartCount < 1 {
		t.Fatalf("restart not counted: %+v", st)
	}
	rt.mu.Lock()
	removed := rt.removes[id]
	rt.mu.Unlock()
	if removed < 1 {
		t.Fatal("the failing container was not removed")
	}

	// Exec probes go through the runtime.
	c.pod("exec-ok", "node-a", `{"readinessProbe":{"exec":["true"],"periodSeconds":1}}`)
	c.pod("exec-bad", "node-a", `{"readinessProbe":{"exec":["false"],"periodSeconds":1}}`)
	eventually(t, 5*time.Second, "exec probe ready", func() bool { return c.status("exec-ok").Ready })
	// exec-bad may not have a status yet: the agent handles pods in turn.
	eventually(t, 5*time.Second, "exec-bad running", func() bool { return c.status("exec-bad").Phase == api.PodRunning })
	time.Sleep(1500 * time.Millisecond) // more than one probe period
	if st := c.status("exec-bad"); st.Ready || st.Phase != api.PodRunning {
		t.Fatalf("exec-bad: %+v", st)
	}
}

// The plan's evidence: an agent may write only its own Node and the status
// of pods bound to it (NodeRestriction). 403 otherwise; 401 without a
// valid token.
func TestNodeRestriction(t *testing.T) {
	c := newCluster(t)
	ctx := context.Background()
	podA := c.pod("on-a", "node-a", "")
	podB := c.pod("on-b", "node-b", "")
	a := client.New(c.url, "token-a")
	b := client.New(c.url, "token-b")

	code := func(err error) int {
		if err == nil {
			return 200
		}
		if n := client.Code(err); n != 0 {
			return n
		}
		t.Fatal(err)
		return 0
	}
	expect := func(what string, err error, want int) {
		t.Helper()
		if got := code(err); got != want {
			t.Errorf("%s: %d (%v), want %d", what, got, err, want)
		}
	}

	// Nodes: own only.
	_, err := a.Create(ctx, nodesRes, "", &api.Object{Metadata: api.Meta{Name: "node-a"}})
	expect("A registers node-a", err, 200)
	_, err = b.Create(ctx, nodesRes, "", &api.Object{Metadata: api.Meta{Name: "node-b"}})
	expect("B registers node-b", err, 200)
	_, err = a.Create(ctx, nodesRes, "", &api.Object{Metadata: api.Meta{Name: "node-c"}})
	expect("A registers node-c", err, 403)
	nb, _ := c.admin.Get(ctx, nodesRes, "", "node-b")
	nb.Status = json.RawMessage(`{"ready":false}`)
	_, err = a.UpdateStatus(ctx, nodesRes, nb)
	expect("A marks node-b not ready", err, 403)
	expect("A deletes node-b", a.Delete(ctx, nodesRes, "", "node-b", ""), 403)
	_, err = a.List(ctx, nodesRes, "")
	expect("A lists nodes", err, 200)

	// Pods: read all, write the status of its own only.
	_, err = a.List(ctx, podsRes, "")
	expect("A lists pods", err, 200)
	_, err = a.Watch(ctx, podsRes, "", "0", 0)
	expect("A watches pods", err, 200)
	sb := *podB
	sb.Status = json.RawMessage(`{"phase":"Failed"}`)
	_, err = a.UpdateStatus(ctx, podsRes, &sb)
	expect("A writes the status of B's pod", err, 403)
	// Claiming in the body that the pod is on node-a changes nothing: the
	// stored binding counts.
	lie := sb
	lie.Spec = json.RawMessage(`{"image":"busybox","nodeName":"node-a"}`)
	_, err = a.UpdateStatus(ctx, podsRes, &lie)
	expect("A writes the status of B's pod, lying about nodeName", err, 403)
	sa := *podA
	sa.Status = json.RawMessage(`{"phase":"Running"}`)
	_, err = a.UpdateStatus(ctx, podsRes, &sa)
	expect("A writes the status of its own pod", err, 200)
	_, err = b.UpdateStatus(ctx, podsRes, &sa)
	expect("B writes the status of A's pod", err, 403)

	moved := *podB
	moved.Spec = json.RawMessage(`{"image":"busybox","nodeName":"node-a"}`)
	_, err = a.Update(ctx, podsRes, &moved)
	expect("A rebinds B's pod to itself", err, 403)
	_, err = a.Create(ctx, podsRes, "default", &api.Object{Metadata: api.Meta{Name: "sneaky"}, Spec: json.RawMessage(`{"image":"x"}`)})
	expect("A creates a pod", err, 403)
	expect("A deletes B's pod", a.Delete(ctx, podsRes, "default", "on-b", ""), 403)
	c.pod("unbound", "", "")
	_, err = a.Bind(ctx, "default", "unbound", "node-a")
	expect("A binds a pod to itself", err, 403)

	// Everything else.
	secrets, _ := api.ResourceByPlural("secrets")
	_, err = a.List(ctx, secrets, "default")
	expect("A lists secrets", err, 403)
	rs, _ := api.ResourceByPlural("replicasets")
	_, err = a.Watch(ctx, rs, "", "0", 0)
	expect("A watches replicasets", err, 403)

	// No token, a wrong token: 401.
	for _, tok := range []string{"", "token-c", "admin-tokenx", "Admin-token"} {
		_, err = client.New(c.url, tok).List(ctx, podsRes, "")
		expect(fmt.Sprintf("token %q", tok), err, 401)
	}
	resp, err := http.Get(c.url + "/healthz")
	if err != nil || resp.StatusCode != 200 {
		t.Fatalf("healthz without a token: %v %v", err, resp)
	}
	resp.Body.Close()
}

func TestTokensFile(t *testing.T) {
	for _, bad := range []string{
		"",
		"# only a comment\n",
		"abc admin\n",                  // not a hash
		hash("x") + "\n",               // no identity
		hash("x") + " root\n",          // unknown identity
		hash("x") + " node:Bad_Name\n", // invalid node name
		hash("x") + " admin\n" + hash("x") + " node:a\n", // same token twice
		"secret-token-in-clear admin\n",
	} {
		if _, err := apiserver.LoadTokens(strings.NewReader(bad)); err == nil {
			t.Errorf("accepted %q", bad)
		}
	}
}

// failureThreshold means consecutive failures: a probe failing every other
// time never kills the container.
func TestLivenessNeedsConsecutiveFailures(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, nil)
	p := c.pod("flaky", "node-a", `{"livenessProbe":{"exec":["flaky"],"periodSeconds":1,"failureThreshold":2}}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "running", func() bool { return c.status("flaky").Phase == api.PodRunning })
	eventually(t, 5*time.Second, "probed a few times", func() bool {
		rt.mu.Lock()
		defer rt.mu.Unlock()
		return rt.execs[id] >= 8
	})
	if n := len(rt.startsOf(id)); n != 1 {
		t.Fatalf("killed although the probe never failed twice in a row: %d starts", n)
	}
}

// No probe runs before initialDelaySeconds: the pod is not Ready yet.
func TestProbesWaitForTheInitialDelay(t *testing.T) {
	c := newCluster(t)
	c.startAgent("node-a", newFake(), nil)
	// 30 probe "seconds" of 50 ms: 1.5 s.
	c.pod("slow", "node-a", `{"readinessProbe":{"exec":["true"],"periodSeconds":1,"initialDelaySeconds":30}}`)
	eventually(t, 5*time.Second, "running", func() bool { return c.status("slow").Phase == api.PodRunning })
	began := time.Now()
	eventually(t, 10*time.Second, "ready", func() bool { return c.status("slow").Ready })
	if waited := time.Since(began); waited < time.Second {
		t.Fatalf("ready %v after running: the initial delay of 1.5 s was not respected", waited)
	}
}

// Pod volumes are directories under VolumeRoot, made on first use and
// kept when the pod goes.
func TestPodVolumes(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	root := t.TempDir()
	c.startAgent("node-a", rt, func(cfg *Config) { cfg.VolumeRoot = root })
	p := c.pod("db", "node-a", `{"volumes":[{"name":"db-data","mountPath":"/data"},{"name":"conf","mountPath":"/etc/db","readOnly":true}]}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "db started", func() bool { return rt.has(id) })
	rt.mu.Lock()
	got := rt.mounts[id]
	rt.mu.Unlock()
	want := []Mount{
		{Host: filepath.Join(root, "default", "db-data"), Path: "/data"},
		{Host: filepath.Join(root, "default", "conf"), Path: "/etc/db", ReadOnly: true},
	}
	// The first mount is always the pod's /etc/hosts (TestHostsFile).
	if len(got) == 0 || got[0].Path != "/etc/hosts" || !got[0].ReadOnly {
		t.Fatalf("mounts %v: no read-only /etc/hosts first", got)
	}
	got = got[1:]
	if fmt.Sprint(got) != fmt.Sprint(want) {
		t.Fatalf("mounts %v, want %v", got, want)
	}
	for _, m := range want {
		if fi, err := os.Stat(m.Host); err != nil || !fi.IsDir() {
			t.Fatalf("%s: %v", m.Host, err)
		}
	}
	os.WriteFile(filepath.Join(want[0].Host, "data"), []byte("kept"), 0o600)
	if err := c.admin.Delete(context.Background(), podsRes, "default", "db", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 5*time.Second, "container removed", func() bool { return !rt.has(id) })
	if b, err := os.ReadFile(filepath.Join(want[0].Host, "data")); err != nil || string(b) != "kept" {
		t.Fatalf("the volume's data went with the pod: %q %v", b, err)
	}
}

// While a container of a deleted pod cannot be removed, no pod with
// volumes starts: it could be the replacement writing to the same data.
// Pods without volumes are not held back.
func TestVolumesWaitForOrphansToGo(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, func(cfg *Config) { cfg.VolumeRoot = t.TempDir() })
	old := c.pod("old", "node-a", `{"volumes":[{"name":"data","mountPath":"/data"}]}`)
	eventually(t, 5*time.Second, "old started", func() bool { return rt.has(ContainerID(old.Metadata.UID)) })
	rt.mu.Lock()
	rt.failRemove = true
	rt.mu.Unlock()
	if err := c.admin.Delete(context.Background(), podsRes, "default", "old", ""); err != nil {
		t.Fatal(err)
	}
	next := c.pod("next", "node-a", `{"volumes":[{"name":"data","mountPath":"/data"}]}`)
	plain := c.pod("plain", "node-a", "")
	eventually(t, 5*time.Second, "plain started", func() bool { return rt.has(ContainerID(plain.Metadata.UID)) })
	time.Sleep(300 * time.Millisecond)
	if rt.has(ContainerID(next.Metadata.UID)) {
		t.Fatal("a pod with volumes started while an orphan was still there")
	}
	rt.mu.Lock()
	rt.failRemove = false
	rt.mu.Unlock()
	eventually(t, 5*time.Second, "next started after the orphan went", func() bool {
		return rt.has(ContainerID(next.Metadata.UID)) && !rt.has(ContainerID(old.Metadata.UID))
	})
}

// The API server already refuses bad names; the agent, which is root and
// builds host paths from them, checks again rather than trust it.
func TestVolumeNamesAreCheckedOnTheNode(t *testing.T) {
	root := t.TempDir()
	a := &Agent{cfg: Config{VolumeRoot: root}}
	for _, bad := range []struct{ ns, name string }{
		{"default", "../escape"}, {"default", "a/b"}, {"..", "data"}, {"default", ""}, {"default", "UP"},
	} {
		if _, err := a.volumes(bad.ns, []api.PodVolume{{Name: bad.name, MountPath: "/data"}}); err == nil {
			t.Errorf("volume %q in %q accepted", bad.name, bad.ns)
		}
	}
	if entries, _ := os.ReadDir(root); len(entries) != 0 {
		t.Fatalf("bad names made directories: %v", entries)
	}
	if _, err := a.volumes("default", []api.PodVolume{{Name: "data", MountPath: "/data"}}); err != nil {
		t.Fatal(err)
	}
}

func (c *cluster) service(name string, port int) {
	c.t.Helper()
	if _, err := c.admin.Create(context.Background(), svcRes, "default", &api.Object{Metadata: api.Meta{Name: name},
		Spec: api.Encode(api.ServiceSpec{Selector: map[string]string{"app": name}, Port: port})}); err != nil {
		c.t.Fatal(err)
	}
}

// Each pod gets an /etc/hosts naming the services of its namespace at the
// service IP, mounted read-only; a new service is added to the file of a
// running pod in place (same inode, which is what the bind mount holds).
func TestHostsFile(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.service("db", 5432)
	if _, err := c.admin.Create(context.Background(), svcRes, "other", &api.Object{Metadata: api.Meta{Name: "elsewhere"},
		Spec: api.Encode(api.ServiceSpec{Selector: map[string]string{"app": "x"}, Port: 99})}); err != nil {
		t.Fatal(err)
	}
	c.startAgent("node-a", rt, func(cfg *Config) { cfg.ServiceIP = "10.88.0.1" })
	p := c.pod("app", "node-a", `{"command":["sleep","1000"]}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "started", func() bool { return rt.has(id) })
	rt.mu.Lock()
	hosts := rt.mounts[id][0]
	rt.mu.Unlock()
	if hosts.Path != "/etc/hosts" || !hosts.ReadOnly {
		t.Fatalf("hosts mount %+v", hosts)
	}
	rt.mu.Lock()
	if h := rt.hostnames[id]; h != "app" {
		t.Errorf("hostname %q, want the pod's name", h)
	}
	rt.mu.Unlock()
	read := func() string { b, _ := os.ReadFile(hosts.Host); return string(b) }
	want := "127.0.0.1\tlocalhost\n::1\tlocalhost\n10.88.0.1\tdb db.default\n"
	if got := read(); got != want {
		t.Fatalf("hosts:\n%s\nwant:\n%s", got, want)
	}
	// Held open, as the container's bind mount holds it: the new content
	// must show through this handle, i.e. the same file was rewritten.
	held, err := os.Open(hosts.Host)
	if err != nil {
		t.Fatal(err)
	}
	defer held.Close()
	c.service("cache", 6379)
	eventually(t, 5*time.Second, "cache added", func() bool { return strings.Contains(read(), "10.88.0.1\tcache cache.default\n") })
	held.Seek(0, io.SeekStart)
	if b, _ := io.ReadAll(held); !strings.Contains(string(b), "cache") {
		t.Fatalf("the hosts file was replaced, not rewritten: the container would keep %q", b)
	}
	if strings.Contains(read(), "elsewhere") {
		t.Fatal("a service of another namespace is in the file")
	}

	// The pod goes: its directory goes with its container. What is not a
	// container's directory stays (the pod root may hold other things).
	dir := filepath.Dir(hosts.Host)
	foreign := filepath.Join(filepath.Dir(dir), "not-a-pod")
	os.Mkdir(foreign, 0o700)
	held.Close()
	if err := c.admin.Delete(context.Background(), podsRes, "default", "app", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 5*time.Second, "pod directory removed", func() bool { _, err := os.Stat(dir); return os.IsNotExist(err) })
	if _, err := os.Stat(foreign); err != nil {
		t.Fatalf("a directory that is not a pod's was removed: %v", err)
	}
}

// A pod's directory stays while its container does: a container that
// could not be removed may still be using its /etc/hosts and secrets.
func TestPodDirectoryOutlivesItsContainerOnly(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	var root string
	c.startAgent("node-a", rt, func(cfg *Config) { root = cfg.PodRoot })
	p := c.pod("app", "node-a", `{"command":["sleep","1000"]}`)
	id := ContainerID(p.Metadata.UID)
	eventually(t, 5*time.Second, "started", func() bool { return rt.has(id) })
	dir := filepath.Join(root, id)
	rt.mu.Lock()
	rt.failRemove = true
	rt.mu.Unlock()
	if err := c.admin.Delete(context.Background(), podsRes, "default", "app", ""); err != nil {
		t.Fatal(err)
	}
	time.Sleep(500 * time.Millisecond) // about 10 reconciles, each failing to remove it
	if _, err := os.Stat(dir); err != nil {
		t.Fatalf("the directory went while its container is still there: %v", err)
	}
	rt.mu.Lock()
	rt.failRemove = false
	rt.mu.Unlock()
	eventually(t, 5*time.Second, "directory removed with the container", func() bool { _, err := os.Stat(dir); return os.IsNotExist(err) })
}

// A secret volume: one read-only file per key, in the pod's directory,
// mounted read-only. The value never reaches a log line, an argument or
// an error; the files go when the pod goes.
func TestSecretVolumes(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	const value = "s3cr3t-value-7f3a9c"
	var logs strings.Builder
	var logMu sync.Mutex
	c.startAgent("node-a", rt, func(cfg *Config) {
		cfg.Log = log.New(writerFunc(func(b []byte) (int, error) { logMu.Lock(); defer logMu.Unlock(); return logs.Write(b) }), "", 0)
	})
	p := c.pod("db", "node-a", `{"command":["sleep","1000"],"volumes":[{"name":"creds","mountPath":"/run/secrets/db","secret":"db-creds"}]}`)
	id := ContainerID(p.Metadata.UID)

	// The secret does not exist yet: the pod waits, saying why.
	eventually(t, 5*time.Second, "waiting for the secret", func() bool {
		o, _ := c.admin.Get(context.Background(), podsRes, "default", "db")
		st, _ := api.Decode[api.PodStatus](o.Status)
		return strings.Contains(st.Message+st.Reason, "db-creds")
	})
	if rt.has(id) {
		t.Fatal("started without its secret")
	}
	if _, err := c.admin.Create(context.Background(), secretsRes, "default", &api.Object{Metadata: api.Meta{Name: "db-creds"},
		Data: map[string]string{"password": value, "user": "ledger"}}); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "started with the secret", func() bool { return rt.has(id) })
	rt.mu.Lock()
	mounts := rt.mounts[id]
	rt.mu.Unlock()
	var m Mount
	for _, x := range mounts {
		if x.Path == "/run/secrets/db" {
			m = x
		}
	}
	if !m.ReadOnly || m.Host == "" {
		t.Fatalf("secret mount %+v in %+v", m, mounts)
	}
	for k, v := range map[string]string{"password": value, "user": "ledger"} {
		b, err := os.ReadFile(filepath.Join(m.Host, k))
		if err != nil || string(b) != v {
			t.Fatalf("%s: %q %v", k, b, err)
		}
		if runtime.GOOS != "windows" {
			if fi, _ := os.Stat(filepath.Join(m.Host, k)); fi.Mode().Perm() != 0o444 {
				t.Fatalf("%s: mode %v", k, fi.Mode())
			}
		}
	}
	logMu.Lock()
	if strings.Contains(logs.String(), value) {
		t.Fatalf("the secret's value is in the agent's log:\n%s", logs.String())
	}
	logMu.Unlock()
	o, _ := c.admin.Get(context.Background(), podsRes, "default", "db")
	if strings.Contains(string(o.Status), value) {
		t.Fatal("the secret's value is in the pod's status")
	}

	if err := c.admin.Delete(context.Background(), podsRes, "default", "db", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 5*time.Second, "secret files removed", func() bool { _, err := os.Stat(m.Host); return os.IsNotExist(err) })
}

type writerFunc func([]byte) (int, error)

func (f writerFunc) Write(b []byte) (int, error) { return f(b) }

// A secret is written only to a directory that passes PodRootCheck (a
// tmpfs): never to a disk. Pods without secrets do not care.
func TestSecretsNeedTmpfs(t *testing.T) {
	c := newCluster(t)
	rt := newFake()
	c.startAgent("node-a", rt, func(cfg *Config) {
		cfg.PodRootCheck = func(dir string) error { return fmt.Errorf("%s is not on a tmpfs", dir) }
	})
	if _, err := c.admin.Create(context.Background(), secretsRes, "default", &api.Object{Metadata: api.Meta{Name: "s"}, Data: map[string]string{"k": "v"}}); err != nil {
		t.Fatal(err)
	}
	withSecret := c.pod("with", "node-a", `{"command":["sleep","1000"],"volumes":[{"name":"s","mountPath":"/s","secret":"s"}]}`)
	plain := c.pod("plain", "node-a", `{"command":["sleep","1000"]}`)
	eventually(t, 5*time.Second, "plain started", func() bool { return rt.has(ContainerID(plain.Metadata.UID)) })
	eventually(t, 5*time.Second, "refused", func() bool {
		o, _ := c.admin.Get(context.Background(), podsRes, "default", "with")
		st, _ := api.Decode[api.PodStatus](o.Status)
		return strings.Contains(st.Message+st.Reason, "tmpfs")
	})
	if rt.has(ContainerID(withSecret.Metadata.UID)) {
		t.Fatal("started with its secret on a disk")
	}
}

// A node reads a secret only while a pod bound to it uses it: not a
// secret of another node's pod, not one no pod uses, never by list or
// watch. Missing and forbidden look the same (403).
func TestNodeReadsOnlyItsPodsSecrets(t *testing.T) {
	c := newCluster(t)
	ctx := context.Background()
	for _, name := range []string{"mine", "theirs", "unused"} {
		if _, err := c.admin.Create(ctx, secretsRes, "default", &api.Object{Metadata: api.Meta{Name: name}, Data: map[string]string{"k": name + "-value"}}); err != nil {
			t.Fatal(err)
		}
	}
	c.pod("a", "node-a", `{"volumes":[{"name":"s","mountPath":"/s","secret":"mine"}]}`)
	c.pod("b", "node-b", `{"volumes":[{"name":"s","mountPath":"/s","secret":"theirs"}]}`)
	c.pod("pending", "", `{"volumes":[{"name":"s","mountPath":"/s","secret":"unused"}]}`) // not bound
	a := client.New(c.url, "token-a")
	if s, err := a.Get(ctx, secretsRes, "default", "mine"); err != nil || s.Data["k"] != "mine-value" {
		t.Fatalf("own pod's secret: %v", err)
	}
	for _, name := range []string{"theirs", "unused", "missing"} {
		if _, err := a.Get(ctx, secretsRes, "default", name); client.Code(err) != 403 {
			t.Errorf("secret %s: %v, want 403", name, err)
		} else if strings.Contains(err.Error(), "-value") {
			t.Errorf("a refusal quotes data: %v", err)
		}
	}
	if _, err := a.List(ctx, secretsRes, "default"); client.Code(err) != 403 {
		t.Errorf("list secrets: %v", err)
	}
	if _, err := a.Get(ctx, secretsRes, "other", "mine"); client.Code(err) != 403 {
		t.Errorf("same name, other namespace: %v", err)
	}
	// The pod goes: so does the right.
	if err := c.admin.Delete(ctx, podsRes, "default", "a", ""); err != nil {
		t.Fatal(err)
	}
	if _, err := a.Get(ctx, secretsRes, "default", "mine"); client.Code(err) != 403 {
		t.Errorf("after the pod is gone: %v", err)
	}
}
