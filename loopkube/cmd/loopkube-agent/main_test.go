package main

// The agent against the real loopbox: needs Linux, root, a static
// busybox and LOOPKUBE_LOOPBOX=/path/to/loopbox. CI runs it on a throwaway
// runner VM; locally only in a dedicated VM or WSL distro, never on a
// machine that matters. Pods use --net none, so the host's network is not
// touched.

import (
	"archive/tar"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"loopkube/internal/agent"
	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/scheduler"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

func loopboxOrSkip(t *testing.T) string {
	bin := os.Getenv("LOOPKUBE_LOOPBOX")
	required := os.Getenv("LOOPKUBE_REQUIRE_LOOPBOX") != ""
	switch {
	case bin == "" && required:
		t.Fatal("LOOPKUBE_REQUIRE_LOOPBOX is set but LOOPKUBE_LOOPBOX is not")
	case bin == "":
		t.Skip("set LOOPKUBE_LOOPBOX to run the agent against loopbox (Linux, root)")
	case runtime.GOOS != "linux" || os.Geteuid() != 0:
		if required {
			t.Fatal("the loopbox tests need Linux and root")
		}
		t.Skip("the loopbox tests need Linux and root")
	}
	return bin
}

// busyboxTar is a one-layer image: /bin/busybox and its applets.
func busyboxTar(t *testing.T) []byte {
	var path string
	for _, p := range []string{"/usr/bin/busybox", "/bin/busybox"} {
		if _, err := os.Stat(p); err == nil {
			path = p
		}
	}
	if path == "" {
		t.Fatal("install busybox-static")
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var buf bytes.Buffer
	tw := tar.NewWriter(&buf)
	add := func(h *tar.Header) {
		h.Format = tar.FormatUSTAR
		if err := tw.WriteHeader(h); err != nil {
			t.Fatal(err)
		}
	}
	add(&tar.Header{Name: "bin/", Typeflag: tar.TypeDir, Mode: 0o755})
	add(&tar.Header{Name: "bin/busybox", Typeflag: tar.TypeReg, Mode: 0o755, Size: int64(len(data))})
	tw.Write(data)
	for _, applet := range []string{"sh", "sleep", "true", "false", "cat", "test", "mkdir", "touch", "rm", "hostname", "httpd", "wget"} {
		add(&tar.Header{Name: "bin/" + applet, Typeflag: tar.TypeSymlink, Linkname: "busybox", Mode: 0o777})
	}
	add(&tar.Header{Name: "tmp/", Typeflag: tar.TypeDir, Mode: 0o755})
	tw.Close()
	return buf.Bytes()
}

func state(t *testing.T, lb *agent.Loopbox, id string) map[string]string {
	out, err := exec.Command(lb.Binary, "--root", lb.Root, "state", id).Output()
	if err != nil {
		return nil
	}
	kv := map[string]string{}
	for _, line := range strings.Split(string(out), "\n") {
		if k, v, ok := strings.Cut(line, "="); ok {
			kv[k] = v
		}
	}
	return kv
}

func ourContainers(t *testing.T, lb *agent.Loopbox) []string {
	out, err := exec.Command(lb.Binary, "--root", lb.Root, "ps").Output()
	if err != nil {
		t.Fatal(err)
	}
	var ids []string
	for _, line := range strings.Split(string(out), "\n")[1:] {
		if f := strings.Fields(line); len(f) > 0 && strings.HasPrefix(f[0], agent.Prefix) {
			ids = append(ids, f[0])
		}
	}
	return ids
}

func eventually(t *testing.T, timeout time.Duration, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(100 * time.Millisecond)
	}
}

func TestAgentOnLoopbox(t *testing.T) {
	bin := loopboxOrSkip(t)
	ctx := context.Background()

	stateDir, _ := os.MkdirTemp("/tmp", "loopkube-agent-state-")
	storeDir, _ := os.MkdirTemp("/tmp", "loopkube-agent-images-")
	podRoot, _ := os.MkdirTemp("/run", "loopkube-agent-pods-")
	lb := &agent.Loopbox{Binary: bin, Root: stateDir, Store: storeDir, Net: "none"}
	t.Cleanup(func() {
		// Whatever the test did, leave no container, then no directory.
		for _, id := range ourContainers(t, lb) {
			lb.Remove(context.Background(), id)
		}
		os.RemoveAll(stateDir)
		os.RemoveAll(storeDir)
		os.RemoveAll(podRoot)
	})

	image := filepath.Join(t.TempDir(), "busybox.tar")
	os.WriteFile(image, busyboxTar(t), 0o600)
	if out, err := exec.Command(bin, "--store", storeDir, "import", "-t", "busybox", image).CombinedOutput(); err != nil {
		t.Fatalf("import: %v %s", err, out)
	}

	// loopdb, then the API server in this process.
	admin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	kube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, admin, kube)
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: admin.Name, Password: admin.Password}, kube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}})
	defer st.Close()
	h := func(s string) string { x := sha256.Sum256([]byte(s)); return hex.EncodeToString(x[:]) }
	tokens, _ := apiserver.LoadTokens(strings.NewReader(h("admin-token") + " admin\n" + h("node-token") + " node:node-1\n" + h("sched-token") + " scheduler\n"))
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	defer ts.Close()
	adm := client.New(ts.URL, "admin-token")

	// LOOPKUBE_AGENT_BIN: a prebuilt agent (for a test machine without Go).
	agentBin := os.Getenv("LOOPKUBE_AGENT_BIN")
	if agentBin == "" {
		agentBin = filepath.Join(t.TempDir(), "loopkube-agent")
		if out, err := exec.Command("go", "build", "-o", agentBin, ".").CombinedOutput(); err != nil {
			t.Fatalf("go build: %v %s", err, out)
		}
	}
	tokenFile := filepath.Join(t.TempDir(), "token")
	os.WriteFile(tokenFile, []byte("node-token\n"), 0o600)
	startAgent := func() *exec.Cmd {
		cmd := exec.Command(agentBin, "--api", ts.URL, "--token-file", tokenFile, "--node", "node-1",
			"--loopbox", bin, "--root", stateDir, "--store", storeDir, "--net", "none", "--pod-root", podRoot,
			"--resync", "200ms", "--heartbeat", "500ms", "--backoff-base", "500ms", "--backoff-max", "2s",
			"--cpus", "2", "--memory", "1g", "--label", "disk=ssd")
		if testing.Verbose() {
			cmd.Stderr = os.Stderr
		}
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
		return cmd
	}
	agentProc := startAgent()

	pods, _ := api.ResourceByPlural("pods")
	mk := func(name string, spec api.PodSpec) *api.Object {
		spec.NodeName = "node-1"
		spec.Image = "busybox"
		o, err := adm.Create(ctx, pods, "default", &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(spec)})
		if err != nil {
			t.Fatal(err)
		}
		return o
	}
	status := func(name string) api.PodStatus {
		o, err := adm.Get(ctx, pods, "default", name)
		if err != nil {
			t.Fatal(err)
		}
		s, _ := api.Decode[api.PodStatus](o.Status)
		return s
	}
	sleeper := mk("sleeper", api.PodSpec{Command: []string{"sleep", "1000"},
		Resources: api.Amounts{MemoryBytes: 64 << 20, MilliCPU: 500, Pids: 32}})
	crasher := mk("crasher", api.PodSpec{Command: []string{"sh", "-c", "exit 3"}})
	// Exec probes through loopbox exec: one passes, one fails, and a
	// liveness probe that fails gets its container restarted.
	execProbe := func(cmd ...string) *api.Probe {
		return &api.Probe{Exec: cmd, PeriodSeconds: 1, FailureThreshold: 2}
	}
	probePods := []*api.Object{
		mk("exec-ready", api.PodSpec{Command: []string{"sleep", "1000"}, ReadinessProbe: execProbe("sh", "-c", "test -e /bin/busybox")}),
		mk("exec-unready", api.PodSpec{Command: []string{"sleep", "1000"}, ReadinessProbe: execProbe("false")}),
		mk("exec-dead", api.PodSpec{Command: []string{"sleep", "1000"}, LivenessProbe: execProbe("false")}),
	}
	sleeperID := agent.ContainerID(sleeper.Metadata.UID)

	eventually(t, 30*time.Second, "sleeper running", func() bool {
		return status("sleeper").Phase == api.PodRunning && state(t, lb, sleeperID)["status"] == "running"
	})
	// The pod's resources became loopbox's cgroup limits.
	cg := "/sys/fs/cgroup/loopbox/" + sleeperID
	for file, want := range map[string]string{"memory.max": "67108864", "cpu.max": "50000 100000", "pids.max": "32"} {
		got, err := os.ReadFile(filepath.Join(cg, file))
		if err != nil || strings.TrimSpace(string(got)) != want {
			t.Errorf("%s: %q (%v), want %q", file, got, err, want)
		}
	}
	initPID := state(t, lb, sleeperID)["init_pid"]

	sawBackOff := false
	eventually(t, 30*time.Second, "crasher restarted twice", func() bool {
		s := status("crasher")
		if s.Reason == "CrashLoopBackOff" {
			sawBackOff = true
		}
		return s.RestartCount >= 2 && s.LastExitCode != nil && *s.LastExitCode == 3
	})
	if !sawBackOff {
		t.Error("crasher never showed CrashLoopBackOff")
	}

	eventually(t, 30*time.Second, "exec readiness probe passes", func() bool { return status("exec-ready").Ready })
	eventually(t, 30*time.Second, "exec liveness probe restarts", func() bool { return status("exec-dead").RestartCount >= 1 })
	if s := status("exec-unready"); s.Ready || s.Phase != api.PodRunning {
		t.Fatalf("exec-unready: %+v", s)
	}
	for _, name := range []string{"exec-ready", "exec-unready", "exec-dead"} {
		if err := adm.Delete(ctx, pods, "default", name, ""); err != nil {
			t.Fatal(err)
		}
	}
	// Wait for these three containers to go. Not "two containers left":
	// the crasher's container exists only for the moment between a start
	// and the agent seeing it exit, so a count misses it most of the time.
	eventually(t, 30*time.Second, "probe pods removed", func() bool {
		left := strings.Join(ourContainers(t, lb), " ")
		for _, p := range probePods {
			if strings.Contains(left, agent.ContainerID(p.Metadata.UID)) {
				return false
			}
		}
		return true
	})

	// kill -9 the agent: the containers do not notice.
	agentProc.Process.Signal(os.Kill)
	agentProc.Wait()
	time.Sleep(time.Second)
	if s := state(t, lb, sleeperID); s["status"] != "running" || s["init_pid"] != initPID {
		t.Fatalf("after kill -9 of the agent the sleeper is %v", s)
	}

	// A new agent adopts it: same process, no second container.
	before := status("sleeper")
	startAgent()
	time.Sleep(3 * time.Second)
	if s := state(t, lb, sleeperID); s["status"] != "running" || s["init_pid"] != initPID {
		t.Fatalf("the new agent replaced the sleeper: %v", s)
	}
	if after := status("sleeper"); after.RestartCount != 0 || after.StartedAt != before.StartedAt {
		t.Fatalf("sleeper status changed across the agent restart: %+v then %+v", before, after)
	}
	if ids := ourContainers(t, lb); len(ids) > 2 {
		t.Fatalf("containers after the restart: %v (2 pods)", ids)
	}

	// The scheduler places unbound pods on the node; the agent runs them.
	// One fits (node selector, 300m next to the sleeper's 500m of 2000m);
	// one asks for more CPU than the node has and stays Pending.
	sctx, stopScheduler := context.WithCancel(ctx)
	schedDone := make(chan struct{})
	go func() {
		scheduler.New(scheduler.Config{Client: client.New(ts.URL, "sched-token"), Resync: 200 * time.Millisecond}).Run(sctx)
		close(schedDone)
	}()
	unbound := func(name string, spec api.PodSpec) *api.Object {
		spec.Image = "busybox"
		o, err := adm.Create(ctx, pods, "default", &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(spec)})
		if err != nil {
			t.Fatal(err)
		}
		return o
	}
	placed := unbound("placed", api.PodSpec{Command: []string{"sleep", "1000"}, NodeSelector: map[string]string{"disk": "ssd"},
		Resources: api.Amounts{MilliCPU: 300, MemoryBytes: 32 << 20}})
	unbound("too-big", api.PodSpec{Command: []string{"sleep", "1000"}, Resources: api.Amounts{MilliCPU: 4000}})
	eventually(t, 30*time.Second, "scheduled pod running", func() bool {
		return status("placed").Phase == api.PodRunning && state(t, lb, agent.ContainerID(placed.Metadata.UID))["status"] == "running"
	})
	eventually(t, 30*time.Second, "too-big unschedulable", func() bool {
		s := status("too-big")
		return s.Reason == scheduler.ReasonUnschedulable && strings.Contains(s.Message, "1 cpu")
	})
	stopScheduler()
	<-schedDone

	// Deleting the pods removes their containers.
	for _, p := range []*api.Object{sleeper, crasher, placed} {
		if err := adm.Delete(ctx, pods, "default", p.Metadata.Name, ""); err != nil {
			t.Fatal(err)
		}
	}
	eventually(t, 30*time.Second, "containers removed", func() bool { return len(ourContainers(t, lb)) == 0 })
	if _, err := os.Stat(cg); err == nil {
		t.Errorf("cgroup %s left behind", cg)
	}
	fmt.Fprintln(os.Stderr, "agent on loopbox: ok")
}
