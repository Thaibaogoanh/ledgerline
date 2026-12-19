package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/pg"
	"loopkube/internal/store"
	"loopkube/internal/testdb"
)

var (
	admin = testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	kube  = testdb.User{Name: "kube", Password: "kube-pw"}
)

var binPath string

// TestMain builds the binary once for all tests.
func TestMain(m *testing.M) {
	dir, err := os.MkdirTemp("", "loopkube-apiserver-test")
	if err != nil {
		panic(err)
	}
	binPath = filepath.Join(dir, "loopkube-apiserver")
	if runtime.GOOS == "windows" {
		binPath += ".exe"
	}
	if out, err := exec.Command("go", "build", "-o", binPath, ".").CombinedOutput(); err != nil {
		fmt.Fprintf(os.Stderr, "go build: %v\n%s", err, out)
		os.Exit(1)
	}
	code := m.Run()
	os.RemoveAll(dir)
	os.Exit(code)
}

func build(t *testing.T) string { return binPath }

// run starts the binary with the password on stdin and waits for its
// "listening on" line when serving.
func run(t *testing.T, bin, password string, args ...string) (*exec.Cmd, string) {
	t.Helper()
	cmd := exec.Command(bin, args...)
	cmd.Stdin = strings.NewReader(password + "\n")
	stderr, _ := cmd.StderrPipe()
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
	lines := make(chan string)
	go func() {
		sc := bufio.NewScanner(stderr)
		for sc.Scan() {
			lines <- sc.Text()
		}
		close(lines)
	}()
	deadline := time.After(30 * time.Second)
	for {
		select {
		case line, ok := <-lines:
			if !ok {
				return cmd, ""
			}
			if _, addr, found := strings.Cut(line, "listening on "); found {
				go func() {
					for range lines {
					}
				}()
				return cmd, "http://" + addr
			}
			if args[0] == "migrate" && strings.Contains(line, "migrated") {
				return cmd, ""
			}
		case <-deadline:
			t.Fatalf("%s did not start", args[0])
		}
	}
}

func get(t *testing.T, url string, into any) int {
	t.Helper()
	resp, err := http.Get(url)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(resp.Body)
	if resp.StatusCode == 200 && into != nil {
		if err := json.Unmarshal(b, into); err != nil {
			t.Fatalf("%v: %s", err, b)
		}
	}
	return resp.StatusCode
}

func post(t *testing.T, url, body string) int {
	t.Helper()
	resp, err := http.Post(url, "application/json", strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	return resp.StatusCode
}

func serveArgs(db *testdb.DB, extra ...string) []string {
	return append([]string{"serve", "--insecure-no-auth", "--insecure-http", "--listen", "127.0.0.1:0", "--db", db.Addr, "--db-user", kube.Name, "--db-password-file", "-"}, extra...)
}

func migrateDB(t *testing.T, bin string, db *testdb.DB, extra ...string) {
	t.Helper()
	cmd, _ := run(t, bin, admin.Password, append([]string{"migrate", "--db", db.Addr, "--admin-user", admin.Name, "--admin-password-file", "-", "--api-user", kube.Name}, extra...)...)
	if err := cmd.Wait(); err != nil {
		t.Fatalf("migrate: %v", err)
	}
}

// Events live in loopdb, not in the API server's memory: after a kill -9
// and a restart, a watcher continues from its last version and gets every
// change exactly once, including those another writer made while this API
// server was dead. (The plan expected 410 here; persisted events do
// better. 410 still happens after compaction, tested below.)
func TestKill9ResumesWithoutLoss(t *testing.T) {
	bin := build(t)
	db := testdb.Start(t, admin, kube)
	migrateDB(t, bin, db)
	server, url := run(t, bin, kube.Password, serveArgs(db)...)

	var l api.List
	if code := get(t, url+"/api/v1/namespaces/default/pods", &l); code != 200 {
		t.Fatalf("list: %d", code)
	}
	since := l.ResourceVersion
	seen := map[string]int{}
	watchOnce := func(url string) {
		var w api.WatchResult
		if code := get(t, fmt.Sprintf("%s/api/v1/watch/pods?namespace=default&resourceVersion=%s&timeoutSeconds=1", url, since), &w); code != 200 {
			t.Fatalf("watch: %d", code)
		}
		for _, e := range w.Events {
			seen[e.Object.Metadata.Name]++
		}
		since = w.ResourceVersion
	}

	for i := range 100 {
		if code := post(t, url+"/api/v1/namespaces/default/pods", fmt.Sprintf(`{"metadata":{"name":"a-%d"},"spec":{"image":"i"}}`, i)); code != 201 {
			t.Fatalf("create: %d", code)
		}
	}
	watchOnce(url) // sees up to 100 (a batch holds 500)

	for i := range 50 {
		post(t, url+"/api/v1/namespaces/default/pods", fmt.Sprintf(`{"metadata":{"name":"b-%d"},"spec":{"image":"i"}}`, i))
	}
	server.Process.Kill() // TerminateProcess on Windows, SIGKILL elsewhere
	server.Wait()

	// Another API server (here: the store directly) keeps writing.
	other := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}})
	defer other.Close()
	pods, _ := api.ResourceByPlural("pods")
	for i := range 50 {
		if _, err := other.Create(context.Background(), pods, "default", &api.Object{Metadata: api.Meta{Name: fmt.Sprintf("c-%d", i)}, Spec: json.RawMessage(`{"image":"i"}`)}); err != nil {
			t.Fatal(err)
		}
	}

	_, url = run(t, bin, kube.Password, serveArgs(db)...)
	for len(seen) < 200 {
		before := since
		watchOnce(url)
		if since == before {
			break
		}
	}
	if len(seen) != 200 {
		t.Fatalf("saw %d distinct pods, want 200", len(seen))
	}
	for name, n := range seen {
		if n != 1 {
			t.Fatalf("%s seen %d times", name, n)
		}
	}
}

// A watcher left behind by compaction gets 410, lists again, and from the
// list's version converges on the same state as the database.
func TestGoneThenRelistConverges(t *testing.T) {
	bin := build(t)
	db := testdb.Start(t, admin, kube)
	migrateDB(t, bin, db)
	_, url := run(t, bin, kube.Password, serveArgs(db, "--retain", "5", "--compact-every", "100ms")...)

	const coll = "/api/v1/namespaces/default/pods"
	var l api.List
	get(t, url+coll, &l)
	stale := l.ResourceVersion
	for i := range 30 {
		post(t, url+coll, fmt.Sprintf(`{"metadata":{"name":"p-%d"},"spec":{"image":"i"}}`, i))
	}
	deadline := time.Now().Add(10 * time.Second)
	for get(t, url+"/api/v1/watch/pods?resourceVersion="+stale+"&timeoutSeconds=0", nil) != 410 {
		if time.Now().After(deadline) {
			t.Fatal("no 410 after compaction")
		}
		time.Sleep(100 * time.Millisecond)
	}

	// Relist, keep watching from it while more changes happen.
	local := map[string]bool{}
	get(t, url+coll, &l)
	for _, o := range l.Items {
		local[o.Metadata.Name] = true
	}
	since := l.ResourceVersion
	for i := range 3 {
		post(t, url+coll, fmt.Sprintf(`{"metadata":{"name":"q-%d"},"spec":{"image":"i"}}`, i))
	}
	req, _ := http.NewRequest("DELETE", url+coll+"/p-0", nil)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	for range 5 {
		var w api.WatchResult
		if code := get(t, url+"/api/v1/watch/pods?namespace=default&timeoutSeconds=0&resourceVersion="+since, &w); code != 200 {
			t.Fatalf("watch after relist: %d", code)
		}
		for _, e := range w.Events {
			if e.Type == "DELETED" {
				delete(local, e.Object.Metadata.Name)
			} else {
				local[e.Object.Metadata.Name] = true
			}
		}
		since = w.ResourceVersion
	}
	get(t, url+coll, &l)
	if len(l.Items) != len(local) {
		t.Fatalf("watcher has %d objects, the store %d", len(local), len(l.Items))
	}
	for _, o := range l.Items {
		if !local[o.Metadata.Name] {
			t.Fatalf("watcher is missing %s", o.Metadata.Name)
		}
	}
	if n, _ := strconv.Atoi(since); n == 0 {
		t.Fatal("no version")
	}
}

func TestPasswordNeverOnTheCommandLine(t *testing.T) {
	bin := build(t)
	cmd := exec.Command(bin, "serve", "--db", "127.0.0.1:1", "--db-user", "kube", "--db-password", "x")
	out, err := cmd.CombinedOutput()
	if err == nil || !strings.Contains(string(out), "flag provided but not defined") {
		t.Fatalf("a --db-password flag must not exist: %v %s", err, out)
	}
	empty := filepath.Join(t.TempDir(), "pw")
	os.WriteFile(empty, nil, 0o600)
	out, err = exec.Command(bin, "serve", "--insecure-no-auth", "--insecure-http", "--db", "127.0.0.1:1", "--db-user", "kube", "--db-password-file", empty).CombinedOutput()
	if err == nil || !strings.Contains(string(out), "empty") {
		t.Fatalf("empty password file: %v %s", err, out)
	}
}

// Authentication is not optional by accident: without a tokens file the
// server refuses to start unless told, in so many words, to run open.
func TestServeRequiresTokens(t *testing.T) {
	bin := build(t)
	out, err := exec.Command(bin, "serve", "--db", "127.0.0.1:1", "--db-user", "kube", "--db-password-file", "-").CombinedOutput()
	if err == nil || !strings.Contains(string(out), "--tokens-file is required") {
		t.Fatalf("serve without tokens: %v %s", err, out)
	}
	clear := filepath.Join(t.TempDir(), "tokens")
	os.WriteFile(clear, []byte("my-secret-token admin\n"), 0o600)
	out, err = exec.Command(bin, "serve", "--tokens-file", clear, "--db", "127.0.0.1:1", "--db-user", "kube", "--db-password-file", "-").CombinedOutput()
	if err == nil || !strings.Contains(string(out), "64 hex digits") || strings.Contains(string(out), "my-secret-token") {
		t.Fatalf("a token in clear must be refused without echoing it: %v %s", err, out)
	}
}
