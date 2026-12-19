package main

// B5 on real loopbox with bridge networking: Services through the node's
// proxy, names through /etc/hosts, a readiness flip taking a pod out of
// rotation, and a Secret that reaches its pod's files and nowhere else.
//
// Bridge networking creates loopbr0 and veth pairs, so this test runs only
// inside a private network namespace and refuses to run anywhere else:
//
//	sudo unshare -n sh -c 'ip link set lo up && LOOPKUBE_REQUIRE_NETNS=1 ./agenttest -test.run TestServicesOnLoopbox'

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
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
	"loopkube/internal/scheduler"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

func privateNetnsOrSkip(t *testing.T) {
	self, err1 := os.Readlink("/proc/self/ns/net")
	init, err2 := os.Readlink("/proc/1/ns/net")
	if err1 == nil && err2 == nil && self != init {
		return
	}
	if os.Getenv("LOOPKUBE_REQUIRE_NETNS") != "" {
		t.Fatal("LOOPKUBE_REQUIRE_NETNS is set but this is the machine's network namespace")
	}
	t.Skip("bridge networking: run inside `unshare -n` (see the file's comment)")
}

func TestServicesOnLoopbox(t *testing.T) {
	bin := loopboxOrSkip(t)
	privateNetnsOrSkip(t)
	ctx := context.Background()

	stateDir, _ := os.MkdirTemp("/tmp", "loopkube-b5-state-")
	storeDir, _ := os.MkdirTemp("/tmp", "loopkube-b5-images-")
	podRoot, _ := os.MkdirTemp("/run", "loopkube-b5-pods-") // /run: a tmpfs
	lb := &agent.Loopbox{Binary: bin, Root: stateDir, Store: storeDir, Net: "bridge"}
	agentLog := filepath.Join(t.TempDir(), "agent.log")
	t.Cleanup(func() {
		for _, id := range ourContainers(t, lb) {
			lb.Remove(context.Background(), id)
		}
		os.RemoveAll(stateDir)
		os.RemoveAll(storeDir)
		os.RemoveAll(podRoot)
	})
	if err := agent.RequireTmpfs(podRoot); err != nil {
		t.Fatal(err)
	}
	image := filepath.Join(t.TempDir(), "busybox.tar")
	os.WriteFile(image, busyboxTar(t), 0o600)
	if out, err := exec.Command(bin, "--store", storeDir, "import", "-t", "busybox", image).CombinedOutput(); err != nil {
		t.Fatalf("import: %v %s", err, out)
	}

	admin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	kube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, admin, kube)
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: admin.Name, Password: admin.Password}, kube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}})
	defer st.Close()
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s node:node-1\n%s scheduler\n%s controller\n",
		hash("admin-token"), hash("node-1-token"), hash("sched-token"), hash("ctl-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	defer ts.Close()
	adm := client.New(ts.URL, "admin-token")

	agentBin := os.Getenv("LOOPKUBE_AGENT_BIN")
	if agentBin == "" {
		agentBin = filepath.Join(t.TempDir(), "loopkube-agent")
		if out, err := exec.Command("go", "build", "-o", agentBin, ".").CombinedOutput(); err != nil {
			t.Fatalf("go build: %v %s", err, out)
		}
	}
	tokenFile := filepath.Join(t.TempDir(), "token")
	os.WriteFile(tokenFile, []byte("node-1-token\n"), 0o600)
	logFile, err := os.Create(agentLog)
	if err != nil {
		t.Fatal(err)
	}
	defer logFile.Close()
	cmd := exec.Command(agentBin, "--api", ts.URL, "--token-file", tokenFile, "--node", "node-1",
		"--loopbox", bin, "--root", stateDir, "--store", storeDir, "--net", "bridge", "--pod-root", podRoot,
		"--resync", "200ms", "--heartbeat", "300ms", "--cpus", "2", "--memory", "1g")
	cmd.Stderr = logFile
	if testing.Verbose() {
		cmd.Stderr = io.MultiWriter(logFile, os.Stderr)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })

	bg, stopAll := context.WithCancel(ctx)
	var wg sync.WaitGroup
	defer func() { stopAll(); wg.Wait() }()
	wg.Add(2)
	go func() {
		defer wg.Done()
		scheduler.New(scheduler.Config{Client: client.New(ts.URL, "sched-token"), Resync: 200 * time.Millisecond}).Run(bg)
	}()
	go func() {
		defer wg.Done()
		controller.New(controller.Config{Client: client.New(ts.URL, "ctl-token"), Resync: 200 * time.Millisecond}).Run(bg)
	}()

	res := func(p string) api.Resource { r, _ := api.ResourceByPlural(p); return r }
	pods, rsets, svcs, secrets := res("pods"), res("replicasets"), res("services"), res("secrets")
	mustCreate := func(r api.Resource, o *api.Object) {
		t.Helper()
		if _, err := adm.Create(ctx, r, "default", o); err != nil {
			t.Fatal(err)
		}
	}
	// Two web pods, each serving its own hostname (= its pod name); Ready
	// while /tmp/ready exists, checked every second.
	mustCreate(rsets, &api.Object{Metadata: api.Meta{Name: "web"}, Spec: api.Encode(api.ReplicaSetSpec{
		Replicas: 2, Selector: map[string]string{"app": "web"},
		Template: api.PodTemplate{Labels: map[string]string{"app": "web"}, Spec: api.PodSpec{Image: "busybox",
			Command:        []string{"sh", "-c", "mkdir -p /www && hostname > /www/index.html && touch /tmp/ready && exec httpd -f -p 8080 -h /www"},
			ReadinessProbe: &api.Probe{Exec: []string{"test", "-e", "/tmp/ready"}, PeriodSeconds: 1, FailureThreshold: 1}}},
	})})
	mustCreate(svcs, &api.Object{Metadata: api.Meta{Name: "web"}, Spec: api.Encode(api.ServiceSpec{
		Selector: map[string]string{"app": "web"}, Port: 80, TargetPort: 8080})})
	raw := make([]byte, 16)
	rand.Read(raw)
	secretValue := "lk-secret-" + hex.EncodeToString(raw)
	mustCreate(secrets, &api.Object{Metadata: api.Meta{Name: "db-creds"}, Data: map[string]string{"password": secretValue}})
	mustCreate(pods, &api.Object{Metadata: api.Meta{Name: "consumer"}, Spec: api.Encode(api.PodSpec{Image: "busybox",
		Command: []string{"sleep", "1000"},
		Volumes: []api.PodVolume{{Name: "creds", MountPath: "/run/secrets/db", Secret: "db-creds"}}})})

	type view struct{ uid, phase, ip string }
	list := func() map[string]view {
		l, err := adm.List(ctx, pods, "default")
		if err != nil {
			t.Fatal(err)
		}
		out := map[string]view{}
		for _, p := range l.Items {
			s, _ := api.Decode[api.PodStatus](p.Status)
			phase := s.Phase
			if s.Phase == api.PodRunning && s.Ready {
				phase = "Ready"
			}
			out[p.Metadata.Name] = view{p.Metadata.UID, phase, s.PodIP}
		}
		return out
	}
	webPods := func() []string {
		var names []string
		for name := range list() {
			if strings.HasPrefix(name, "web-") {
				names = append(names, name)
			}
		}
		return names
	}
	httpc := &http.Client{Timeout: 2 * time.Second, Transport: &http.Transport{DisableKeepAlives: true}}
	get := func() (string, error) {
		resp, err := httpc.Get("http://10.88.0.1:80/")
		if err != nil {
			return "", err
		}
		defer resp.Body.Close()
		b, err := io.ReadAll(resp.Body)
		return strings.TrimSpace(string(b)), err
	}
	eventually(t, 60*time.Second, "both web pods Ready and in the service", func() bool {
		names := webPods()
		if len(names) != 2 {
			return false
		}
		seen := map[string]bool{}
		for range 6 {
			if name, err := get(); err == nil {
				seen[name] = true
			}
		}
		return seen[names[0]] && seen[names[1]] && list()["consumer"].phase == "Ready"
	})
	names := webPods()
	t.Logf("web pods %v answer through 10.88.0.1:80", names)

	// In turn, through the proxy: each pod gets half.
	counts := map[string]int{}
	for range 20 {
		name, err := get()
		if err != nil {
			t.Fatal(err)
		}
		counts[name]++
	}
	if counts[names[0]] != 10 || counts[names[1]] != 10 {
		t.Fatalf("answers %v, want 10 each", counts)
	}

	// From inside a pod, by name: /etc/hosts says web is the service IP.
	consumer := agent.ContainerID(list()["consumer"].uid)
	execIn := func(id string, cmdline ...string) (string, error) {
		out, err := exec.Command(bin, append([]string{"--root", stateDir, "exec", id, "--"}, cmdline...)...).Output()
		return strings.TrimSpace(string(out)), err
	}
	if out, err := execIn(consumer, "wget", "-q", "-T", "2", "-O", "-", "http://web/"); err != nil || (out != names[0] && out != names[1]) {
		t.Fatalf("wget http://web/ from a pod: %q %v", out, err)
	}
	if out, err := execIn(consumer, "cat", "/etc/hosts"); err != nil || !strings.Contains(out, "10.88.0.1\tweb web.default") {
		t.Fatalf("/etc/hosts in the pod: %q %v", out, err)
	}

	// The secret: readable in the pod, read-only, on a tmpfs on the host.
	if out, err := execIn(consumer, "cat", "/run/secrets/db/password"); err != nil || out != secretValue {
		t.Fatalf("the secret in the pod: %v", err) // the value itself is not printed
	}
	if _, err := execIn(consumer, "sh", "-c", "echo x > /run/secrets/db/password"); err == nil {
		t.Fatal("the secret volume is writable")
	}
	secretDir := filepath.Join(podRoot, consumer, "secrets", "creds")
	if err := agent.RequireTmpfs(secretDir); err != nil {
		t.Fatal(err)
	}

	// Readiness: take one pod out. The pod's status says not Ready within
	// a probe period or so; from that moment the proxy must stop sending to
	// it within one probe period (1 s).
	victim, other := names[0], names[1]
	victimID := agent.ContainerID(list()[victim].uid)
	type answer struct {
		at   time.Time
		name string
	}
	var mu sync.Mutex
	var answers []answer
	stopAsking := make(chan struct{})
	var asking sync.WaitGroup
	asking.Add(1)
	go func() {
		defer asking.Done()
		for {
			select {
			case <-stopAsking:
				return
			default:
			}
			if name, err := get(); err == nil {
				mu.Lock()
				answers = append(answers, answer{time.Now(), name})
				mu.Unlock()
			}
			time.Sleep(20 * time.Millisecond)
		}
	}()
	flipped := time.Now()
	if _, err := execIn(victimID, "rm", "/tmp/ready"); err != nil {
		t.Fatal(err)
	}
	var notReady time.Time
	eventually(t, 10*time.Second, victim+" not Ready", func() bool {
		if list()[victim].phase != "Ready" {
			notReady = time.Now()
			return true
		}
		return false
	})
	time.Sleep(3 * time.Second)
	close(stopAsking)
	asking.Wait()
	var lastVictim time.Time
	afterOther := 0
	for _, a := range answers {
		if a.name == victim {
			lastVictim = a.at
		}
		if a.name == other && a.at.After(notReady) {
			afterOther++
		}
	}
	stopped := lastVictim.Sub(notReady)
	t.Logf("ready file removed -> pod not Ready: %v; not Ready -> last answer from %s: %v; %d answers from %s after",
		notReady.Sub(flipped).Round(time.Millisecond), victim, stopped.Round(time.Millisecond), afterOther, other)
	if stopped > time.Second {
		t.Fatalf("%s still answered %v after it was not Ready (one probe period is 1s)", victim, stopped)
	}
	if afterOther == 0 {
		t.Fatal("the service stopped answering altogether")
	}

	// Nowhere else: not in any file loopbox or the agent wrote (logs,
	// state), not in any process's command line or environment.
	needle := []byte(secretValue)
	var found []string
	for _, root := range []string{stateDir, storeDir, podRoot, filepath.Dir(agentLog)} {
		filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
			if err != nil || !info.Mode().IsRegular() {
				return nil
			}
			if strings.HasPrefix(path, secretDir+"/") {
				return nil // the secret volume itself
			}
			if b, err := os.ReadFile(path); err == nil && bytes.Contains(b, needle) {
				found = append(found, path)
			}
			return nil
		})
	}
	procs, _ := filepath.Glob("/proc/[0-9]*")
	for _, p := range procs {
		for _, f := range []string{"cmdline", "environ"} {
			if b, err := os.ReadFile(filepath.Join(p, f)); err == nil && bytes.Contains(b, needle) {
				found = append(found, filepath.Join(p, f))
			}
		}
	}
	if len(found) > 0 {
		t.Fatalf("the secret's value is in: %v", found)
	}
	t.Logf("secret not found in %d processes' cmdline/environ, the agent's log, loopbox state and logs", len(procs))

	// The pod goes, and its secret files with it.
	if err := adm.Delete(ctx, pods, "default", "consumer", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 30*time.Second, "secret files removed", func() bool {
		_, err := os.Stat(secretDir)
		return os.IsNotExist(err)
	})
	fmt.Fprintln(os.Stderr, "services on loopbox: ok")
}
