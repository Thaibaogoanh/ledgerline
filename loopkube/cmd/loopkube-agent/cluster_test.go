package main

// B4 on real loopbox: two agents (two "nodes" on this machine, each with
// its own loopbox state root, image store and volume root), the scheduler
// and the controller manager. Linux, root, LOOPKUBE_LOOPBOX; see
// main_test.go.

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"fmt"
	"net"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"loopkube/internal/agent"
	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/controller"
	"loopkube/internal/pg"
	"loopkube/internal/pki"
	"loopkube/internal/scheduler"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

type testNode struct {
	name    string
	lb      *agent.Loopbox
	volumes string
	podRoot string
	proc    *exec.Cmd
}

func TestControllersOnLoopbox(t *testing.T) {
	bin := loopboxOrSkip(t)
	ctx := context.Background()

	image := filepath.Join(t.TempDir(), "busybox.tar")
	os.WriteFile(image, busyboxTar(t), 0o600)
	nodes := map[string]*testNode{}
	for _, name := range []string{"node-1", "node-2"} {
		stateDir, _ := os.MkdirTemp("/tmp", "loopkube-b4-state-")
		storeDir, _ := os.MkdirTemp("/tmp", "loopkube-b4-images-")
		volumes, _ := os.MkdirTemp("/tmp", "loopkube-b4-volumes-")
		// Each agent its own pod root: an agent removes the directories in
		// it that do not belong to its containers.
		podRoot, _ := os.MkdirTemp("/run", "loopkube-b4-pods-")
		n := &testNode{name: name, lb: &agent.Loopbox{Binary: bin, Root: stateDir, Store: storeDir, Net: "none"}, volumes: volumes, podRoot: podRoot}
		nodes[name] = n
		t.Cleanup(func() {
			for _, id := range ourContainers(t, n.lb) {
				n.lb.Remove(context.Background(), id)
			}
			os.RemoveAll(stateDir)
			os.RemoveAll(storeDir)
			os.RemoveAll(volumes)
			os.RemoveAll(podRoot)
		})
		if out, err := exec.Command(bin, "--store", storeDir, "import", "-t", "busybox", image).CombinedOutput(); err != nil {
			t.Fatalf("import: %v %s", err, out)
		}
	}

	admin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	kube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, admin, kube)
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: admin.Name, Password: admin.Password}, kube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}})
	defer st.Close()
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s node:node-1\n%s node:node-2\n%s scheduler\n%s controller\n",
		hash("admin-token"), hash("node-1-token"), hash("node-2-token"), hash("sched-token"), hash("ctl-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	// Over TLS, as a real cluster runs: a certificate from the cluster's
	// own CA, which the agents are given with --ca (B6).
	pkiDir := filepath.Join(t.TempDir(), "pki")
	if _, err := pki.Init(pkiDir, pki.InitOptions{IPs: []net.IP{net.ParseIP("127.0.0.1")}}); err != nil {
		t.Fatal(err)
	}
	caFile := filepath.Join(pkiDir, pki.CAFile)
	cert, err := tls.LoadX509KeyPair(filepath.Join(pkiDir, pki.ServerFile), filepath.Join(pkiDir, pki.ServerKeyFile))
	if err != nil {
		t.Fatal(err)
	}
	ts := httptest.NewUnstartedServer(srv)
	ts.TLS = &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13}
	ts.StartTLS()
	defer ts.Close()
	as := func(token string) *client.Client {
		f := filepath.Join(t.TempDir(), "token")
		os.WriteFile(f, []byte(token+"\n"), 0o600)
		c, err := client.Load(ts.URL, f, caFile)
		if err != nil {
			t.Fatal(err)
		}
		return c
	}
	adm := as("admin-token")

	agentBin := os.Getenv("LOOPKUBE_AGENT_BIN")
	if agentBin == "" {
		agentBin = filepath.Join(t.TempDir(), "loopkube-agent")
		if out, err := exec.Command("go", "build", "-o", agentBin, ".").CombinedOutput(); err != nil {
			t.Fatalf("go build: %v %s", err, out)
		}
	}
	startAgent := func(n *testNode) {
		tokenFile := filepath.Join(t.TempDir(), "token")
		os.WriteFile(tokenFile, []byte(n.name+"-token\n"), 0o600)
		cmd := exec.Command(agentBin, "--api", ts.URL, "--ca", caFile, "--token-file", tokenFile, "--node", n.name,
			"--loopbox", bin, "--root", n.lb.Root, "--store", n.lb.Store, "--net", "none", "--volume-root", n.volumes, "--pod-root", n.podRoot,
			"--resync", "200ms", "--heartbeat", "300ms", "--cpus", "2", "--memory", "1g")
		if testing.Verbose() {
			cmd.Stderr = os.Stderr
		}
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		n.proc = cmd
		t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
	}
	for _, n := range nodes {
		startAgent(n)
	}
	bg, stopAll := context.WithCancel(ctx)
	var wg sync.WaitGroup
	defer func() { stopAll(); wg.Wait() }()
	wg.Add(2)
	go func() {
		defer wg.Done()
		scheduler.New(scheduler.Config{Client: as("sched-token"), Resync: 200 * time.Millisecond, LeaseGrace: 2 * time.Second}).Run(bg)
	}()
	go func() {
		defer wg.Done()
		controller.New(controller.Config{Client: as("ctl-token"), Resync: 200 * time.Millisecond,
			LeaseGrace: 2 * time.Second, EvictAfter: 2 * time.Second}).Run(bg)
	}()

	rsRes, _ := api.ResourceByPlural("replicasets")
	ssRes, _ := api.ResourceByPlural("statefulsets")
	pods, _ := api.ResourceByPlural("pods")
	nodesRes, _ := api.ResourceByPlural("nodes")
	small := api.Amounts{MilliCPU: 100, MemoryBytes: 16 << 20}
	if _, err := adm.Create(ctx, ssRes, "default", &api.Object{Metadata: api.Meta{Name: "db"}, Spec: api.Encode(api.StatefulSetSpec{
		Replicas: 1, VolumeMount: "/data",
		Template: api.PodTemplate{Labels: map[string]string{"app": "db"}, Spec: api.PodSpec{Image: "busybox", Resources: small,
			Command: []string{"sh", "-c", "echo started >> /data/log; exec sleep 1000"}}},
	})}); err != nil {
		t.Fatal(err)
	}
	if _, err := adm.Create(ctx, rsRes, "default", &api.Object{Metadata: api.Meta{Name: "web"}, Spec: api.Encode(api.ReplicaSetSpec{
		Replicas: 4, Selector: map[string]string{"app": "web"},
		Template: api.PodTemplate{Labels: map[string]string{"app": "web"}, Spec: api.PodSpec{Image: "busybox", Resources: small,
			Command: []string{"sleep", "1000"}}},
	})}); err != nil {
		t.Fatal(err)
	}

	type view struct {
		uid, node, phase string
		restarts         int
	}
	list := func() map[string]view {
		l, err := adm.List(ctx, pods, "default")
		if err != nil {
			t.Fatal(err)
		}
		out := map[string]view{}
		for _, p := range l.Items {
			spec, _ := api.Decode[api.PodSpec](p.Spec)
			s, _ := api.Decode[api.PodStatus](p.Status)
			out[p.Metadata.Name] = view{p.Metadata.UID, spec.NodeName, s.Phase, s.RestartCount}
		}
		return out
	}
	running := func(n *testNode, uid string) bool {
		return state(t, n.lb, agent.ContainerID(uid))["status"] == "running"
	}
	webRunning := func(where string) int {
		count := 0
		for name, v := range list() {
			if strings.HasPrefix(name, "web-") && v.phase == api.PodRunning && (where == "" || v.node == where) && running(nodes[v.node], v.uid) {
				count++
			}
		}
		return count
	}

	// Never two db-0 containers at once, across both nodes, for the whole
	// test: every incarnation of db-0 (each has its own uid) is watched.
	var mu sync.Mutex
	dbUIDs := map[string]bool{}
	maxDB := 0
	wg.Add(1)
	go func() {
		defer wg.Done()
		for bg.Err() == nil {
			if v, ok := list()["db-0"]; ok {
				mu.Lock()
				dbUIDs[v.uid] = true
				mu.Unlock()
			}
			n := 0
			for _, node := range nodes {
				for _, id := range ourContainers(t, node.lb) {
					mu.Lock()
					for uid := range dbUIDs {
						if id == agent.ContainerID(uid) && state(t, node.lb, id)["status"] == "running" {
							n++
						}
					}
					mu.Unlock()
				}
			}
			mu.Lock()
			maxDB = max(maxDB, n)
			mu.Unlock()
			time.Sleep(100 * time.Millisecond)
		}
	}()

	eventually(t, 60*time.Second, "db-0 and 4 web pods running", func() bool {
		v, ok := list()["db-0"]
		return ok && v.phase == api.PodRunning && running(nodes[v.node], v.uid) && webRunning("") == 4
	})
	first := list()["db-0"]
	lost, other := nodes[first.node], nodes["node-1"]
	if lost.name == "node-1" {
		other = nodes["node-2"]
	}
	if webRunning(lost.name) == 0 {
		t.Fatalf("setup: no web pod on %s next to db-0; nothing to evict", lost.name)
	}
	t.Logf("db-0 on %s with %d web pods; %d web on %s", lost.name, webRunning(lost.name), webRunning(other.name), other.name)

	// The node with db-0 loses its agent (kill -9): no more heartbeats.
	lost.proc.Process.Kill()
	lost.proc.Wait()
	eventually(t, 30*time.Second, lost.name+" NotReady", func() bool {
		n, _ := adm.Get(ctx, nodesRes, "", lost.name)
		s, _ := api.Decode[api.NodeStatus](n.Status)
		return !s.Ready && s.NotReadySince != ""
	})
	// The stateless pods move: 4 web pods run on the other node.
	eventually(t, 60*time.Second, "web pods replaced on "+other.name, func() bool { return webRunning(other.name) == 4 })
	// db-0 does not: same pod, still bound to the lost node, and its
	// container there still runs (the node is only cut off).
	if v := list()["db-0"]; v.uid != first.uid || v.node != lost.name {
		t.Fatalf("db-0 moved: %+v (was %+v)", v, first)
	}
	if !running(lost, first.uid) {
		t.Fatal("db-0's container on the lost node stopped")
	}

	// The agent comes back: the node is Ready again, it adopts db-0 and
	// removes the containers of the evicted web pods.
	startAgent(lost)
	eventually(t, 30*time.Second, lost.name+" Ready and cleaned up", func() bool {
		n, _ := adm.Get(ctx, nodesRes, "", lost.name)
		s, _ := api.Decode[api.NodeStatus](n.Status)
		return s.Ready && len(ourContainers(t, lost.lb)) == 1
	})

	// Delete db-0: the stateful set makes it again, pinned to the node its
	// data is on, and it finds that data.
	if err := adm.Delete(ctx, pods, "default", "db-0", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 60*time.Second, "new db-0 running", func() bool {
		v, ok := list()["db-0"]
		return ok && v.uid != first.uid && v.phase == api.PodRunning && running(nodes[v.node], v.uid)
	})
	second := list()["db-0"]
	if second.node != lost.name || second.restarts != 0 {
		t.Fatalf("new db-0: %+v", second)
	}
	logFile := filepath.Join(lost.volumes, "default", controller.VolumeName("db", 0), "log")
	if b, err := os.ReadFile(logFile); err != nil || string(b) != "started\nstarted\n" {
		t.Fatalf("the volume of db-0: %q %v", b, err)
	}

	mu.Lock()
	defer mu.Unlock()
	if maxDB != 1 {
		t.Fatalf("at most %d db-0 containers ran at once, want exactly 1", maxDB)
	}
	t.Logf("db-0 incarnations seen: %d, most running at once: %d", len(dbUIDs), maxDB)
	fmt.Fprintln(os.Stderr, "controllers on loopbox: ok")
}

func hash(s string) string {
	x := sha256.Sum256([]byte(s))
	return hex.EncodeToString(x[:])
}
