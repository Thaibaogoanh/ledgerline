package main

import (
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

	"loopkube/internal/api"
	"loopkube/internal/apiserver"
	"loopkube/internal/client"
	"loopkube/internal/pg"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

func TestRunNeedsAToken(t *testing.T) {
	if err := run([]string{}); err == nil || !strings.Contains(err.Error(), "--token-file is required") {
		t.Fatalf("no token file: %v", err)
	}
	empty := filepath.Join(t.TempDir(), "token")
	os.WriteFile(empty, []byte("\n"), 0o600)
	if err := run([]string{"--api", "http://127.0.0.1:6443", "--token-file", empty}); err == nil || !strings.Contains(err.Error(), "empty") {
		t.Fatalf("empty token file: %v", err)
	}
}

// The binary binds a pod, and a kill -9 in the middle of work costs
// nothing: the next one starts from a fresh list.
func TestBinarySchedulesAndSurvivesKill9(t *testing.T) {
	dbAdmin := testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	dbKube := testdb.User{Name: "kube", Password: "kube-pw"}
	db := testdb.Start(t, dbAdmin, dbKube)
	ctx := context.Background()
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: dbAdmin.Name, Password: dbAdmin.Password}, dbKube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: dbKube.Name, Password: dbKube.Password}})
	t.Cleanup(st.Close)
	sum := func(s string) string { h := sha256.Sum256([]byte(s)); return hex.EncodeToString(h[:]) }
	tokens, err := apiserver.LoadTokens(strings.NewReader(fmt.Sprintf("%s admin\n%s scheduler\n", sum("admin-token"), sum("sched-token"))))
	if err != nil {
		t.Fatal(err)
	}
	srv := apiserver.New(st)
	srv.Tokens = tokens
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	admin := client.New(ts.URL, "admin-token")
	nodes, _ := api.ResourceByPlural("nodes")
	pods, _ := api.ResourceByPlural("pods")
	if _, err := admin.Create(ctx, nodes, "", &api.Object{Metadata: api.Meta{Name: "n"},
		Status: api.Encode(api.NodeStatus{Capacity: api.Amounts{MilliCPU: 1000}, Ready: true, HeartbeatTime: time.Now().UTC().Format(time.RFC3339Nano)})}); err != nil {
		t.Fatal(err)
	}

	bin := filepath.Join(t.TempDir(), "loopkube-scheduler")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-o", bin, ".").CombinedOutput(); err != nil {
		t.Fatalf("go build: %v\n%s", err, out)
	}
	tokenFile := filepath.Join(t.TempDir(), "token")
	os.WriteFile(tokenFile, []byte("sched-token\n"), 0o600)
	start := func() *exec.Cmd {
		cmd := exec.Command(bin, "--api", ts.URL, "--token-file", tokenFile, "--resync", "100ms")
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		return cmd
	}
	bound := func(name string) bool {
		o, err := admin.Get(ctx, pods, "default", name)
		if err != nil {
			t.Fatal(err)
		}
		spec, _ := api.Decode[api.PodSpec](o.Spec)
		return spec.NodeName == "n"
	}
	wait := func(name string) {
		t.Helper()
		for deadline := time.Now().Add(20 * time.Second); !bound(name); {
			if time.Now().After(deadline) {
				t.Fatalf("%s never bound", name)
			}
			time.Sleep(50 * time.Millisecond)
		}
	}
	mk := func(name string) {
		if _, err := admin.Create(ctx, pods, "default", &api.Object{Metadata: api.Meta{Name: name},
			Spec: api.Encode(api.PodSpec{Image: "i", Resources: api.Amounts{MilliCPU: 100}})}); err != nil {
			t.Fatal(err)
		}
	}

	first := start()
	mk("one")
	wait("one")
	first.Process.Kill() // SIGKILL
	first.Wait()
	mk("two") // created while no scheduler runs
	second := start()
	defer func() { second.Process.Kill(); second.Wait() }()
	wait("two")
	if !bound("one") {
		t.Fatal("one lost its binding")
	}
}
