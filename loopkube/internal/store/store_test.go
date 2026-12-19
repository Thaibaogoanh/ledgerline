package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/pg"
	"loopkube/internal/testdb"
)

var (
	admin = testdb.User{Name: "admin", Password: "admin-pw", Superuser: true}
	kube  = testdb.User{Name: "kube", Password: "kube-pw"}
)

func cfg(db *testdb.DB, u testdb.User) pg.Config {
	return pg.Config{Addr: db.Addr, User: u.Name, Password: u.Password}
}

// setup starts a loopdb, migrates it and opens a store as the API user.
func setup(t *testing.T, opts Options) (*testdb.DB, *Store) {
	t.Helper()
	db := testdb.Start(t, admin, kube)
	if err := Migrate(context.Background(), cfg(db, admin), kube.Name); err != nil {
		t.Fatal(err)
	}
	opts.DB = cfg(db, kube)
	s := New(opts)
	t.Cleanup(s.Close)
	return db, s
}

var (
	pods  = mustRes("pods")
	nodes = mustRes("nodes")
)

func mustRes(p string) api.Resource {
	r, ok := api.ResourceByPlural(p)
	if !ok {
		panic(p)
	}
	return r
}

// pod makes a pod object; the spec gets an image unless it has one, since
// a pod without an image is invalid.
func pod(name, spec string) *api.Object {
	m := map[string]any{}
	if spec != "" {
		if err := json.Unmarshal([]byte(spec), &m); err != nil {
			panic(err)
		}
	}
	if _, ok := m["image"]; !ok {
		m["image"] = "busybox"
	}
	return &api.Object{Metadata: api.Meta{Name: name}, Spec: api.Encode(m)}
}

// readyNode stores a Ready node with the given capacity.
func readyNode(t *testing.T, s *Store, name string, capacity api.Amounts, maxPods int64, labels map[string]string) {
	t.Helper()
	testdb.Must(s.Create(context.Background(), nodes, "", &api.Object{
		Metadata: api.Meta{Name: name, Labels: labels},
		Spec:     api.Encode(api.NodeSpec{}),
		Status:   api.Encode(api.NodeStatus{Capacity: capacity, MaxPods: maxPods, Ready: true}),
	}))
}

func TestMigrateTwiceIsHarmless(t *testing.T) {
	db, _ := setup(t, Options{})
	if err := Migrate(context.Background(), cfg(db, admin), kube.Name); err != nil {
		t.Fatalf("second migrate: %v", err)
	}
}

func TestCreateGetUpdateDelete(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()

	in := pod("web-1", `{"image":"nginx"}`)
	in.Metadata.UID = "forged"
	in.Metadata.ResourceVersion = "999"
	created, err := s.Create(ctx, pods, "default", in)
	if err != nil {
		t.Fatal(err)
	}
	if created.Metadata.UID == "forged" || created.Metadata.ResourceVersion != "1" || created.Metadata.Generation != 1 {
		t.Fatalf("server-owned fields not set by the server: %+v", created.Metadata)
	}
	if created.Kind != "Pod" || created.APIVersion != api.APIVersion || created.Metadata.Namespace != "default" {
		t.Fatalf("kind/apiVersion/namespace: %+v", created)
	}
	if _, err := s.Create(ctx, pods, "default", pod("web-1", "")); !errors.Is(err, ErrExists) {
		t.Fatalf("duplicate create: %v", err)
	}
	// Same name in another namespace is another object.
	if _, err := s.Create(ctx, pods, "other", pod("web-1", "")); err != nil {
		t.Fatal(err)
	}

	got, err := s.Get(ctx, pods, "default", "web-1")
	if err != nil || got.Metadata.UID != created.Metadata.UID {
		t.Fatalf("get: %v %+v", err, got)
	}

	// Status update: keeps spec, does not bump generation.
	st := *got
	st.Status = json.RawMessage(`{"phase":"Running"}`)
	st.Spec = json.RawMessage(`{"image":"ignored"}`)
	afterStatus, err := s.Update(ctx, pods, "default", &st, true)
	if err != nil {
		t.Fatal(err)
	}
	if !api.SameJSON(afterStatus.Spec, created.Spec) || afterStatus.Metadata.Generation != 1 || string(afterStatus.Status) != `{"phase":"Running"}` {
		t.Fatalf("status update: %+v", afterStatus)
	}

	// Main update: keeps status, bumps generation only if spec changed.
	up := *afterStatus
	up.Status = nil
	up.Metadata.Labels = map[string]string{"app": "web"}
	same, err := s.Update(ctx, pods, "default", &up, false)
	if err != nil {
		t.Fatal(err)
	}
	if same.Metadata.Generation != 1 || string(same.Status) != `{"phase":"Running"}` || same.Metadata.Labels["app"] != "web" {
		t.Fatalf("label-only update: %+v", same)
	}
	up2 := *same
	up2.Spec = json.RawMessage(`{"image":"nginx:2"}`)
	changed, err := s.Update(ctx, pods, "default", &up2, false)
	if err != nil {
		t.Fatal(err)
	}
	if changed.Metadata.Generation != 2 {
		t.Fatalf("spec change: generation %d", changed.Metadata.Generation)
	}

	// A stale version is a conflict; a missing one is invalid.
	if _, err := s.Update(ctx, pods, "default", &up2, false); !errors.Is(err, ErrConflict) {
		t.Fatalf("stale update: %v", err)
	}
	noRV := *changed
	noRV.Metadata.ResourceVersion = ""
	if _, err := s.Update(ctx, pods, "default", &noRV, false); !errors.Is(err, ErrInvalid) {
		t.Fatalf("update without version: %v", err)
	}
	otherUID := *changed
	otherUID.Metadata.UID = "someone-else"
	if _, err := s.Update(ctx, pods, "default", &otherUID, false); !errors.Is(err, ErrConflict) {
		t.Fatalf("uid mismatch: %v", err)
	}

	if _, err := s.Delete(ctx, pods, "default", "web-1", "1"); !errors.Is(err, ErrConflict) {
		t.Fatalf("delete with stale version: %v", err)
	}
	if _, err := s.Delete(ctx, pods, "default", "web-1", changed.Metadata.ResourceVersion); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Get(ctx, pods, "default", "web-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("get after delete: %v", err)
	}
	if _, err := s.Delete(ctx, pods, "default", "web-1", ""); !errors.Is(err, ErrNotFound) {
		t.Fatalf("second delete: %v", err)
	}
	if _, err := s.Update(ctx, pods, "default", changed, false); !errors.Is(err, ErrNotFound) {
		t.Fatalf("update after delete: %v", err)
	}
}

func TestValidation(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	for _, c := range []struct {
		res       api.Resource
		ns, name  string
		objNS     string
		wantError error
	}{
		{pods, "default", "Bad_Name", "", ErrInvalid},
		{pods, "default", "", "", ErrInvalid},
		{pods, "", "x", "", ErrInvalid},             // namespaced kind without namespace
		{nodes, "default", "n1", "", ErrInvalid},    // cluster-scoped kind with namespace
		{pods, "default", "x", "other", ErrInvalid}, // body disagrees with URL
		{pods, "a/b", "x", "", ErrInvalid},
		{nodes, "", "node-1", "", nil},
	} {
		o := pod(c.name, "")
		o.Metadata.Namespace = c.objNS
		_, err := s.Create(ctx, c.res, c.ns, o)
		if (c.wantError == nil) != (err == nil) || (c.wantError != nil && !errors.Is(err, c.wantError)) {
			t.Errorf("create %s %q/%q: %v, want %v", c.res.Plural, c.ns, c.name, err, c.wantError)
		}
	}
}

func TestListIsScoped(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	for _, ns := range []string{"a", "b"} {
		for i := range 3 {
			testdb.Must(s.Create(ctx, pods, ns, pod(fmt.Sprintf("p%d", i), "")))
		}
	}
	testdb.Must(s.Create(ctx, nodes, "", pod("n1", "")))
	// "a-x" sorts right after "a/"... keys: pods/a/..., pods/a-x/...
	testdb.Must(s.Create(ctx, pods, "a-x", pod("p9", "")))
	// ... and "ab" right after "a0": a range ending past "pods/a0" takes it.
	testdb.Must(s.Create(ctx, pods, "ab", pod("p8", "")))

	for _, c := range []struct {
		res  api.Resource
		ns   string
		want int
	}{{pods, "a", 3}, {pods, "b", 3}, {pods, "a-x", 1}, {pods, "ab", 1}, {pods, "", 8}, {nodes, "", 1}, {pods, "none", 0}} {
		l, err := s.List(ctx, c.res, c.ns)
		if err != nil {
			t.Fatal(err)
		}
		if len(l.Items) != c.want || l.ResourceVersion != "9" {
			t.Errorf("list %s %q: %d items at %s, want %d at 9", c.res.Plural, c.ns, len(l.Items), l.ResourceVersion, c.want)
		}
		for _, o := range l.Items {
			if c.ns != "" && o.Metadata.Namespace != c.ns {
				t.Errorf("list %q returned %s/%s", c.ns, o.Metadata.Namespace, o.Metadata.Name)
			}
		}
	}
}

// Two writers with the same expected version: one wins, one gets a
// conflict, every time.
func TestConcurrentUpdatesExactlyOneWins(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	cur := testdb.Must(s.Create(ctx, pods, "default", pod("race", `{"n":0}`)))
	for round := range 50 {
		var wg sync.WaitGroup
		results := make([]error, 2)
		outs := make([]*api.Object, 2)
		for i := range 2 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				o := *cur
				o.Spec = json.RawMessage(fmt.Sprintf(`{"image":"i","n":%d,"by":%d}`, round, i))
				outs[i], results[i] = s.Update(ctx, pods, "default", &o, false)
			}()
		}
		wg.Wait()
		won, lost := 0, 0
		for i, err := range results {
			switch {
			case err == nil:
				won++
				cur = outs[i]
			case errors.Is(err, ErrConflict):
				lost++
			default:
				t.Fatalf("round %d: %v", round, err)
			}
		}
		if won != 1 || lost != 1 {
			t.Fatalf("round %d: %d won, %d lost", round, won, lost)
		}
	}
}

func TestBindExactlyOnce(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	testdb.Must(s.Create(ctx, pods, "default", pod("p", `{"image":"x"}`)))
	for i := range 8 {
		readyNode(t, s, fmt.Sprintf("node-%d", i), api.Amounts{}, 0, nil)
	}
	var wg sync.WaitGroup
	errs := make([]error, 8)
	for i := range errs {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, errs[i] = s.Bind(ctx, "default", "p", fmt.Sprintf("node-%d", i))
		}()
	}
	wg.Wait()
	winner := -1
	for i, err := range errs {
		if err == nil {
			if winner >= 0 {
				t.Fatalf("two binds won: %d and %d", winner, i)
			}
			winner = i
		} else if !errors.Is(err, ErrConflict) {
			t.Fatal(err)
		}
	}
	if winner < 0 {
		t.Fatal("no bind won")
	}
	got := testdb.Must(s.Get(ctx, pods, "default", "p"))
	var spec map[string]string
	json.Unmarshal(got.Spec, &spec)
	if spec["nodeName"] != fmt.Sprintf("node-%d", winner) || spec["image"] != "x" {
		t.Fatalf("spec after bind: %s", got.Spec)
	}
	if _, err := s.Bind(ctx, "default", "missing", "node-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("bind a missing pod: %v", err)
	}
	if _, err := s.Bind(ctx, "default", "p", "Bad Node"); !errors.Is(err, ErrInvalid) {
		t.Fatalf("bind to an invalid node name: %v", err)
	}
}

func watchWrites() int {
	if n, err := strconv.Atoi(os.Getenv("LOOPKUBE_WATCH_WRITES")); err == nil && n > 0 {
		return n
	}
	return 10_000
}

// A watcher that starts from a list's version sees every later change
// exactly once and in order, while several writers run concurrently.
func TestWatchSeesEveryChangeExactlyOnce(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	// Something before the list: must not be seen by the watch.
	testdb.Must(s.Create(ctx, pods, "default", pod("before", "")))
	testdb.Must(s.Create(ctx, nodes, "", pod("unrelated-node", "")))
	start := testdb.Must(s.List(ctx, pods, "default"))
	since, _ := strconv.ParseInt(start.ResourceVersion, 10, 64)

	total := watchWrites()
	const writers = 4
	expected := make(map[string]bool) // "type name rv"
	var mu sync.Mutex
	var wg sync.WaitGroup
	began := time.Now()
	for w := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := w; i < total; i += writers {
				name := fmt.Sprintf("p-%d", i)
				var o *api.Object
				var typ string
				var err error
				switch {
				case i%3 == 2 && i >= writers: // update an earlier pod of this writer
					name = fmt.Sprintf("p-%d", i-writers)
					var cur *api.Object
					if cur, err = s.Get(ctx, pods, "default", name); err == nil {
						cur.Spec = json.RawMessage(fmt.Sprintf(`{"image":"i","i":%d}`, i))
						o, err = s.Update(ctx, pods, "default", cur, false)
						typ = "MODIFIED"
					} else if errors.Is(err, ErrNotFound) {
						// The earlier pod was itself an update target; make one.
						o, err = s.Create(ctx, pods, "default", pod(fmt.Sprintf("p-%d", i), ""))
						name, typ = fmt.Sprintf("p-%d", i), "ADDED"
					}
				case i%7 == 6:
					o, err = s.Create(ctx, pods, "elsewhere", pod(name, "")) // filtered out
					typ = ""
				default:
					o, err = s.Create(ctx, pods, "default", pod(name, ""))
					typ = "ADDED"
				}
				if err != nil {
					t.Error(err)
					return
				}
				if typ != "" {
					mu.Lock()
					expected[typ+" "+name+" "+o.Metadata.ResourceVersion] = true
					mu.Unlock()
				}
			}
		}()
	}

	seen := make(map[string]bool)
	done := make(chan struct{})
	go func() { wg.Wait(); close(done) }()
	writersDone := false
	last := since
	for {
		res, err := s.Watch(ctx, pods, "default", since, 2*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		for _, e := range res.Events {
			rv, _ := strconv.ParseInt(e.Object.Metadata.ResourceVersion, 10, 64)
			if rv <= last {
				t.Fatalf("event %s %s at %d after %d: out of order or repeated", e.Type, e.Object.Metadata.Name, rv, last)
			}
			last = rv
			if e.Object.Metadata.Namespace != "default" {
				t.Fatalf("event from namespace %q", e.Object.Metadata.Namespace)
			}
			key := e.Type + " " + e.Object.Metadata.Name + " " + e.Object.Metadata.ResourceVersion
			if seen[key] {
				t.Fatalf("duplicate %s", key)
			}
			seen[key] = true
		}
		next, _ := strconv.ParseInt(res.ResourceVersion, 10, 64)
		if next < since {
			t.Fatalf("watch went back from %d to %d", since, next)
		}
		since = next
		if writersDone && len(res.Events) == 0 {
			break
		}
		select {
		case <-done:
			writersDone = true
		default:
		}
	}
	if t.Failed() {
		return
	}
	for k := range expected {
		if !seen[k] {
			t.Errorf("missed %s", k)
		}
	}
	for k := range seen {
		if !expected[k] {
			t.Errorf("unexpected %s", k)
		}
	}
	t.Logf("%d writes, %d watched events in %v", total, len(seen), time.Since(began).Round(time.Millisecond))
}

func TestWatchWaitsAndTimesOut(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	l := testdb.Must(s.List(ctx, pods, "default"))
	since, _ := strconv.ParseInt(l.ResourceVersion, 10, 64)

	t0 := time.Now()
	res := testdb.Must(s.Watch(ctx, pods, "default", since, 300*time.Millisecond))
	if len(res.Events) != 0 || time.Since(t0) < 300*time.Millisecond {
		t.Fatalf("empty watch: %d events after %v", len(res.Events), time.Since(t0))
	}

	go func() {
		time.Sleep(200 * time.Millisecond)
		s.Create(ctx, pods, "default", pod("late", ""))
	}()
	t0 = time.Now()
	res = testdb.Must(s.Watch(ctx, pods, "default", since, 10*time.Second))
	if len(res.Events) != 1 || res.Events[0].Object.Metadata.Name != "late" {
		t.Fatalf("watch: %+v", res)
	}
	// Woken by the commit, not by the 1 s poll.
	if d := time.Since(t0); d > 900*time.Millisecond {
		t.Fatalf("watch took %v to notice a local write", d)
	}

	if _, err := s.Watch(ctx, pods, "default", since+100, 0); !errors.Is(err, ErrInvalid) {
		t.Fatalf("watch from the future: %v", err)
	}
}

// A second store on the same database (another API server) sees writes
// it did not make itself, through the poll.
func TestWatchSeesOtherServersWrites(t *testing.T) {
	db, s := setup(t, Options{})
	ctx := context.Background()
	other := New(Options{DB: cfg(db, kube)})
	defer other.Close()
	go func() {
		time.Sleep(100 * time.Millisecond)
		other.Create(ctx, pods, "default", pod("from-other", ""))
	}()
	t0 := time.Now()
	res := testdb.Must(s.Watch(ctx, pods, "default", 0, 10*time.Second))
	if len(res.Events) != 1 || res.Events[0].Object.Metadata.Name != "from-other" {
		t.Fatalf("watch: %+v", res)
	}
	// Seen by the 1 s poll, not at the end of the timeout.
	if d := time.Since(t0); d > 3*time.Second {
		t.Fatalf("another server's write took %v to be seen", d)
	}
}

func TestCompactionGivesGoneThenRelistConverges(t *testing.T) {
	_, s := setup(t, Options{Retain: 10})
	ctx := context.Background()
	for i := range 30 {
		testdb.Must(s.Create(ctx, pods, "default", pod(fmt.Sprintf("p-%d", i), "")))
	}
	// Before compaction, a watch from 0 replays all 30.
	res := testdb.Must(s.Watch(ctx, pods, "default", 0, 0))
	if len(res.Events) != 30 {
		t.Fatalf("before compaction: %d events", len(res.Events))
	}
	if err := s.Compact(ctx); err != nil {
		t.Fatal(err)
	}
	if err := s.Compact(ctx); err != nil { // nothing more to do
		t.Fatal(err)
	}
	if _, err := s.Watch(ctx, pods, "default", 5, 0); !errors.Is(err, ErrGone) {
		t.Fatalf("watch from a compacted version: %v", err)
	}
	// Exactly the retained window is still there.
	res = testdb.Must(s.Watch(ctx, pods, "default", 20, 0))
	if len(res.Events) != 10 {
		t.Fatalf("watch from 20: %d events", len(res.Events))
	}
	// The client's recovery: list, then watch from the list's version.
	l := testdb.Must(s.List(ctx, pods, "default"))
	if len(l.Items) != 30 {
		t.Fatalf("relist: %d items", len(l.Items))
	}
	since, _ := strconv.ParseInt(l.ResourceVersion, 10, 64)
	testdb.Must(s.Create(ctx, pods, "default", pod("after", "")))
	res = testdb.Must(s.Watch(ctx, pods, "default", since, time.Second))
	if len(res.Events) != 1 || res.Events[0].Object.Metadata.Name != "after" {
		t.Fatalf("watch after relist: %+v", res)
	}
}

// The API user can do its job and nothing more.
func TestLeastPrivilege(t *testing.T) {
	db, _ := setup(t, Options{})
	ctx := context.Background()
	a := testdb.Must(pg.Connect(ctx, cfg(db, admin)))
	defer a.Close()
	testdb.Must(a.Exec(ctx, "CREATE TABLE secrets_elsewhere (id BIGINT PRIMARY KEY, v TEXT)"))

	k := testdb.Must(pg.Connect(ctx, cfg(db, kube)))
	defer k.Close()
	for _, stmt := range []string{
		"DROP TABLE kube_events",
		"SELECT * FROM secrets_elsewhere",
		"INSERT INTO secrets_elsewhere VALUES (1, 'x')",
		"CREATE TABLE mine (id BIGINT PRIMARY KEY)",
		"GRANT SELECT ON kube_objects TO kube",
	} {
		_, err := k.Exec(ctx, stmt)
		if !pg.IsCode(err, "42501") {
			t.Errorf("%s as the API user: %v, want 42501", stmt, err)
		}
	}
	if _, err := k.Exec(ctx, "SELECT rv FROM kube_counter WHERE id = 1"); err != nil {
		t.Errorf("the API user cannot read its own table: %v", err)
	}
}

// While loopdb is down every call says ErrUnavailable (503), never stale
// data; after it is back the same store works again without a restart.
func TestUnavailableThenRecovers(t *testing.T) {
	db, s := setup(t, Options{})
	ctx := context.Background()
	testdb.Must(s.Create(ctx, pods, "default", pod("p", "")))
	db.Stop()

	short, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	if _, err := s.Get(short, pods, "default", "p"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("get while down: %v", err)
	}
	if _, err := s.List(short, pods, "default"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("list while down: %v", err)
	}
	if _, err := s.Create(short, pods, "default", pod("q", "")); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("create while down: %v", err)
	}
	if _, err := s.Watch(short, pods, "default", 0, time.Second); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("watch while down: %v", err)
	}

	db.Restart()
	got, err := s.Get(ctx, pods, "default", "p")
	if err != nil || got.Metadata.Name != "p" {
		t.Fatalf("get after restart: %v", err)
	}
	if _, err := s.Get(ctx, pods, "default", "q"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("the create made while down must not exist: %v", err)
	}
	testdb.Must(s.Create(ctx, pods, "default", pod("q", "")))
}

// A watch of one kind never returns another kind's events, also when it
// spans all namespaces.
func TestWatchFiltersByKind(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	testdb.Must(s.Create(ctx, nodes, "", pod("n1", "")))
	testdb.Must(s.Create(ctx, pods, "default", pod("p1", "")))
	testdb.Must(s.Create(ctx, mustRes("services"), "default", &api.Object{Metadata: api.Meta{Name: "svc"}, Spec: json.RawMessage(`{"selector":{"app":"x"},"port":80}`)}))
	res := testdb.Must(s.Watch(ctx, pods, "", 0, 0))
	if len(res.Events) != 1 || res.Events[0].Object.Kind != "Pod" {
		t.Fatalf("pod watch: %+v", res.Events)
	}
	res = testdb.Must(s.Watch(ctx, nodes, "", 0, 0))
	if len(res.Events) != 1 || res.Events[0].Object.Kind != "Node" {
		t.Fatalf("node watch: %+v", res.Events)
	}
}

// A watcher more than one batch (500 events) behind gets them all, over
// several answers, and none twice.
func TestWatchCatchesUpAcrossBatches(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	const n = 1200
	for i := range n {
		testdb.Must(s.Create(ctx, pods, "default", pod(fmt.Sprintf("p-%d", i), "")))
	}
	seen := map[string]bool{}
	var since int64
	answers := 0
	for len(seen) < n {
		res := testdb.Must(s.Watch(ctx, pods, "default", since, 0))
		answers++
		if len(res.Events) == 0 {
			t.Fatalf("stuck at %d with %d of %d seen", since, len(seen), n)
		}
		for _, e := range res.Events {
			if seen[e.Object.Metadata.Name] {
				t.Fatalf("%s twice", e.Object.Metadata.Name)
			}
			seen[e.Object.Metadata.Name] = true
		}
		since, _ = strconv.ParseInt(res.ResourceVersion, 10, 64)
	}
	if answers != 3 {
		t.Fatalf("%d answers for %d events, want 3 (batches of 500)", answers, n)
	}
}

// Pods are the one kind the agent acts on: their spec is checked on
// create and on update, never on a status update.
func TestPodSpecIsValidated(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	for _, spec := range []string{
		`{}`, `{"image":""}`, `{"image":"i","restartPolicy":"Sometimes"}`,
		`{"image":"i","livenessProbe":{}}`, `{"image":"i","livenessProbe":{"tcpPort":80,"exec":["true"]}}`,
		`{"image":"i","livenessProbe":{"tcpPort":70000}}`, `{"image":"i","resources":{"memoryBytes":-1}}`,
		`{"image":5}`, `[1]`,
	} {
		o := &api.Object{Metadata: api.Meta{Name: "p"}, Spec: json.RawMessage(spec)}
		if _, err := s.Create(ctx, pods, "default", o); !errors.Is(err, ErrInvalid) {
			t.Errorf("create with spec %s: %v", spec, err)
		}
	}
	good := testdb.Must(s.Create(ctx, pods, "default", pod("p", `{"restartPolicy":"Never","livenessProbe":{"exec":["true"]}}`)))
	bad := *good
	bad.Spec = json.RawMessage(`{}`)
	if _, err := s.Update(ctx, pods, "default", &bad, false); !errors.Is(err, ErrInvalid) {
		t.Errorf("update to an invalid spec: %v", err)
	}
	if _, err := s.Update(ctx, pods, "default", &bad, true); err != nil {
		t.Errorf("a status update does not look at the spec: %v", err)
	}
	// Pod volumes.
	for _, spec := range []string{
		`{"image":"i","volumes":[{"name":"Bad","mountPath":"/d"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"rel"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"/a/../b"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"/proc/x"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"/"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"/a"},{"name":"d","mountPath":"/b"}]}`,
		`{"image":"i","volumes":[{"name":"d","mountPath":"/a"},{"name":"e","mountPath":"/a"}]}`,
	} {
		o := &api.Object{Metadata: api.Meta{Name: "v"}, Spec: json.RawMessage(spec)}
		if _, err := s.Create(ctx, pods, "default", o); !errors.Is(err, ErrInvalid) {
			t.Errorf("create with spec %s: %v", spec, err)
		}
	}
	testdb.Must(s.Create(ctx, pods, "default", pod("v", `{"volumes":[{"name":"data","mountPath":"/data","readOnly":true}]}`)))

	// The kinds controllers act on.
	tmpl := `"template":{"labels":{"app":"x"},"spec":{"image":"i"}}`
	for plural, specs := range map[string][]string{
		"replicasets": {
			`{"replicas":1,` + tmpl + `}`,                                                       // no selector
			`{"replicas":1,"selector":{"app":"y"},` + tmpl + `}`,                                // selector does not match
			`{"replicas":-1,"selector":{"app":"x"},` + tmpl + `}`,                               // negative
			`{"replicas":1,"selector":{"app":"x"},"template":{"labels":{"app":"x"},"spec":{}}}`, // bad pod spec
			`{"replicas":1,"selector":{"app":"x"},"template":{"labels":{"app":"x"},"spec":{"image":"i","restartPolicy":"Never"}}}`,
			`{"replicas":1,"selector":{"app":"x"},"template":{"labels":{"app":"x"},"spec":{"image":"i","nodeName":"n"}}}`,
		},
		"statefulsets": {
			`{"replicas":-1,` + tmpl + `}`,
			`{"replicas":1,"volumeMount":"data",` + tmpl + `}`,
			`{"replicas":1,"volumeMount":"/dev/x",` + tmpl + `}`,
			`{"replicas":1,"volumeMount":"/d","template":{"spec":{"image":"i","volumes":[{"name":"v","mountPath":"/d"}]}}}`,
			`{"replicas":1,"template":{"spec":{"image":"i","nodeSelector":{"loopkube/node-name":"n"}}}}`,
		},
		"jobs": {
			`{"template":{"spec":{"image":"i"}}}`, // Always (the default) never completes
			`{"template":{"spec":{"image":"i","restartPolicy":"Always"}}}`,
			`{"backoffLimit":-1,"template":{"spec":{"image":"i","restartPolicy":"Never"}}}`,
			`{"template":{"spec":{"image":"i","restartPolicy":"Never","nodeName":"n"}}}`,
			`{"template":{"spec":{"restartPolicy":"Never"}}}`, // bad pod spec
		},
	} {
		for _, spec := range specs {
			o := &api.Object{Metadata: api.Meta{Name: "w"}, Spec: json.RawMessage(spec)}
			if _, err := s.Create(ctx, mustRes(plural), "default", o); !errors.Is(err, ErrInvalid) {
				t.Errorf("create %s with spec %s: %v", plural, spec, err)
			}
		}
	}
	testdb.Must(s.Create(ctx, mustRes("replicasets"), "default", &api.Object{Metadata: api.Meta{Name: "r"}, Spec: json.RawMessage(`{"replicas":2,"selector":{"app":"x"},` + tmpl + `}`)}))
	testdb.Must(s.Create(ctx, mustRes("statefulsets"), "default", &api.Object{Metadata: api.Meta{Name: "s"}, Spec: json.RawMessage(`{"replicas":2,"volumeMount":"/data",` + tmpl + `}`)}))
	for i, spec := range []string{
		`{"template":{"spec":{"image":"i","restartPolicy":"Never"}}}`,
		`{"backoffLimit":0,"template":{"spec":{"image":"i","restartPolicy":"OnFailure"}}}`,
	} {
		testdb.Must(s.Create(ctx, mustRes("jobs"), "default", &api.Object{Metadata: api.Meta{Name: fmt.Sprint("j", i)}, Spec: json.RawMessage(spec)}))
	}
	// A stateful set's name ends up in pod and volume names: a DNS label
	// of at most 50 characters (room for "-<ordinal>" and "data-").
	ssSpec := json.RawMessage(`{"replicas":1,` + tmpl + `}`)
	for _, name := range []string{strings.Repeat("a", 51), "Bad", "a.b"} {
		if _, err := s.Create(ctx, mustRes("statefulsets"), "default", &api.Object{Metadata: api.Meta{Name: name}, Spec: ssSpec}); !errors.Is(err, ErrInvalid) {
			t.Errorf("stateful set named %q: %v", name, err)
		}
	}
	testdb.Must(s.Create(ctx, mustRes("statefulsets"), "default", &api.Object{Metadata: api.Meta{Name: strings.Repeat("a", 50)}, Spec: ssSpec}))

	// Services, endpoints, secrets.
	for plural, specs := range map[string][]string{
		"services": {
			`{"port":80}`, // no selector
			`{"selector":{"app":"x"}}`,
			`{"selector":{"app":"x"},"port":65536}`,
			`{"selector":{"app":"x"},"port":80,"targetPort":-1}`,
		},
		"endpoints": {
			`{"addresses":[{"ip":"x","port":80,"pod":"a"}]}`,
			`{"addresses":[{"ip":"::1","port":80,"pod":"a"}]}`,
			`{"addresses":[{"ip":"10.0.0.1","port":0,"pod":"a"}]}`,
			`{"addresses":[{"ip":"10.0.0.1","port":80,"pod":"b"},{"ip":"10.0.0.2","port":80,"pod":"a"}]}`,
		},
	} {
		for _, spec := range specs {
			o := &api.Object{Metadata: api.Meta{Name: "w"}, Spec: json.RawMessage(spec)}
			if _, err := s.Create(ctx, mustRes(plural), "default", o); !errors.Is(err, ErrInvalid) {
				t.Errorf("create %s with spec %s: %v", plural, spec, err)
			}
		}
	}
	testdb.Must(s.Create(ctx, mustRes("services"), "default", &api.Object{Metadata: api.Meta{Name: "svc"}, Spec: json.RawMessage(`{"selector":{"app":"x"},"port":80}`)}))
	testdb.Must(s.Create(ctx, mustRes("endpoints"), "default", &api.Object{Metadata: api.Meta{Name: "svc"},
		Spec: json.RawMessage(`{"addresses":[{"ip":"10.88.0.2","port":80,"pod":"a","node":"n"},{"ip":"10.88.0.3","port":80,"pod":"b","node":"n"}]}`)}))
	for _, key := range []string{"../x", "a/b", "..data", "", "a b"} {
		o := &api.Object{Metadata: api.Meta{Name: "sec"}, Data: map[string]string{key: "hunter2"}}
		_, err := s.Create(ctx, mustRes("secrets"), "default", o)
		if !errors.Is(err, ErrInvalid) || strings.Contains(err.Error(), "hunter2") {
			t.Errorf("secret key %q: %v", key, err)
		}
	}
	if _, err := s.Create(ctx, pods, "default", &api.Object{Metadata: api.Meta{Name: "data"}, Spec: pod("x", "").Spec, Data: map[string]string{"a": "b"}}); !errors.Is(err, ErrInvalid) {
		t.Errorf("a pod with data: %v", err)
	}
	testdb.Must(s.Create(ctx, mustRes("secrets"), "default", &api.Object{Metadata: api.Meta{Name: "sec"}, Data: map[string]string{"password": "p", "tls.crt": "c"}}))
	// Secret volumes, and /etc/hosts is the agent's.
	for _, spec := range []string{
		`{"image":"i","volumes":[{"name":"s","mountPath":"/s","secret":"Bad_Name"}]}`,
		`{"image":"i","volumes":[{"name":"h","mountPath":"/etc/hosts"}]}`,
	} {
		if _, err := s.Create(ctx, pods, "default", &api.Object{Metadata: api.Meta{Name: "sv"}, Spec: json.RawMessage(spec)}); !errors.Is(err, ErrInvalid) {
			t.Errorf("create pod with spec %s: %v", spec, err)
		}
	}
	testdb.Must(s.Create(ctx, pods, "default", pod("sv", `{"volumes":[{"name":"s","mountPath":"/run/secrets/db","secret":"sec"}]}`)))
}

// A service's port is the cluster's: taken once, by create or update,
// also when many try at the same time.
func TestServicePortsAreUnique(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	svcs := mustRes("services")
	mk := func(ns, name string, port int) (*api.Object, error) {
		return s.Create(ctx, svcs, ns, &api.Object{Metadata: api.Meta{Name: name},
			Spec: json.RawMessage(fmt.Sprintf(`{"selector":{"app":"x"},"port":%d}`, port))})
	}
	a := testdb.Must(mk("default", "a", 80))
	if _, err := mk("other", "b", 80); !errors.Is(err, ErrConflict) || !strings.Contains(err.Error(), "default/a") {
		t.Fatalf("second service on port 80: %v", err)
	}
	b := testdb.Must(mk("other", "b", 81))
	// Updating a service to its own port is fine; to another's is not.
	a.Spec = json.RawMessage(`{"selector":{"app":"y"},"port":80}`)
	a = testdb.Must(s.Update(ctx, svcs, "default", a, false))
	b.Spec = json.RawMessage(`{"selector":{"app":"x"},"port":80}`)
	if _, err := s.Update(ctx, svcs, "other", b, false); !errors.Is(err, ErrConflict) {
		t.Fatalf("update to a taken port: %v", err)
	}
	// Racing creates: exactly one wins each port.
	var wg sync.WaitGroup
	var won atomic.Int64
	for i := range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if _, err := mk("default", fmt.Sprintf("race-%d", i), 9000); err == nil {
				won.Add(1)
			} else if !errors.Is(err, ErrConflict) {
				t.Error(err)
			}
		}()
	}
	wg.Wait()
	if won.Load() != 1 {
		t.Fatalf("%d services got port 9000", won.Load())
	}
	// A deleted service frees its port.
	testdb.Must(s.Delete(ctx, svcs, "default", "a", ""))
	testdb.Must(mk("other", "c", 80))
}

// A guard sees the stored object inside the transaction and can refuse.
func TestUpdateIfGuard(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	p := testdb.Must(s.Create(ctx, pods, "default", pod("p", `{"nodeName":"a"}`)))
	onNode := func(node string) Guard {
		return func(stored *api.Object) error {
			spec, _ := api.Decode[api.PodSpec](stored.Spec)
			if spec.NodeName != node {
				return ErrForbidden
			}
			return nil
		}
	}
	upd := *p
	upd.Status = json.RawMessage(`{"phase":"Running"}`)
	// The request body claims node b; the stored object says a.
	upd.Spec = json.RawMessage(`{"image":"busybox","nodeName":"b"}`)
	if _, err := s.UpdateIf(ctx, pods, "default", &upd, true, onNode("b")); !errors.Is(err, ErrForbidden) {
		t.Fatalf("guard for node b: %v", err)
	}
	if _, err := s.UpdateIf(ctx, pods, "default", &upd, true, onNode("a")); err != nil {
		t.Fatalf("guard for node a: %v", err)
	}
	// A refused update wrote nothing: no version was used up visibly.
	got := testdb.Must(s.Get(ctx, pods, "default", "p"))
	if string(got.Status) != `{"phase":"Running"}` {
		t.Fatalf("status: %s", got.Status)
	}
}

// Bind refuses what does not fit the node as stored, whatever the caller
// believes: the guarantee does not depend on the scheduler being right.
func TestBindChecksTheNode(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	readyNode(t, s, "small", api.Amounts{MilliCPU: 1000, MemoryBytes: 1 << 30, Pids: 100}, 3, map[string]string{"disk": "ssd"})
	testdb.Must(s.Create(ctx, nodes, "", &api.Object{Metadata: api.Meta{Name: "down"}, Status: api.Encode(api.NodeStatus{Capacity: api.Amounts{MilliCPU: 8000}})}))
	testdb.Must(s.Create(ctx, nodes, "", &api.Object{Metadata: api.Meta{Name: "cordoned"}, Spec: api.Encode(api.NodeSpec{Unschedulable: true}), Status: api.Encode(api.NodeStatus{Capacity: api.Amounts{MilliCPU: 8000}, Ready: true})}))
	refused := func(name, spec, node, want string) {
		t.Helper()
		testdb.Must(s.Create(ctx, pods, "default", pod(name, spec)))
		_, err := s.Bind(ctx, "default", name, node)
		if !errors.Is(err, ErrConflict) || !strings.Contains(err.Error(), want) {
			t.Fatalf("bind %s to %s: %v, want a conflict about %q", name, node, err, want)
		}
		got := testdb.Must(s.Get(ctx, pods, "default", name))
		if sp, _ := api.Decode[api.PodSpec](got.Spec); sp.NodeName != "" {
			t.Fatalf("a refused bind still bound %s to %s", name, sp.NodeName)
		}
	}
	refused("to-down", "", "down", "not ready")
	refused("to-cordoned", "", "cordoned", "cordoned")
	refused("to-nowhere", "", "nowhere", "does not exist")
	refused("wrong-label", `{"nodeSelector":{"disk":"hdd"}}`, "small", "disk=hdd")
	refused("no-label", `{"nodeSelector":{"zone":"a"}}`, "small", "zone=a")
	// The node-name key matches the name, never a label: a node claiming
	// the label cannot take a pod pinned to another node.
	readyNode(t, s, "spoof", api.Amounts{MilliCPU: 8000}, 0, map[string]string{api.NodeNameKey: "small"})
	refused("pinned", `{"nodeSelector":{"loopkube/node-name":"small"}}`, "spoof", "loopkube/node-name=small")
	testdb.Must(s.Create(ctx, pods, "default", pod("pinned-ok", `{"nodeSelector":{"loopkube/node-name":"spoof"}}`)))
	testdb.Must(s.Bind(ctx, "default", "pinned-ok", "spoof"))
	refused("too-big-cpu", `{"resources":{"milliCPU":1001}}`, "small", "cpu")
	refused("too-big-mem", `{"resources":{"memoryBytes":1073741825}}`, "small", "memory")
	refused("too-big-pids", `{"resources":{"pids":101}}`, "small", "pids")

	// Requests add up across pods; finished pods give theirs back.
	testdb.Must(s.Create(ctx, pods, "default", pod("a", `{"resources":{"milliCPU":600,"memoryBytes":536870912},"nodeSelector":{"disk":"ssd"}}`)))
	testdb.Must(s.Bind(ctx, "default", "a", "small"))
	refused("b", `{"resources":{"milliCPU":500}}`, "small", "cpu 600 + 500 > 1000")
	testdb.Must(s.Create(ctx, pods, "default", pod("c", `{"resources":{"milliCPU":400,"memoryBytes":536870912}}`)))
	testdb.Must(s.Bind(ctx, "default", "c", "small")) // exactly full
	done := testdb.Must(s.Get(ctx, pods, "default", "a"))
	done.Status = api.Encode(api.PodStatus{Phase: api.PodSucceeded})
	testdb.Must(s.Update(ctx, pods, "default", done, true))
	testdb.Must(s.Bind(ctx, "default", "b", "small")) // a's room is free again

	// maxPods counts pods, whatever they request: c, b and one more.
	testdb.Must(s.Create(ctx, pods, "default", pod("d", "")))
	testdb.Must(s.Bind(ctx, "default", "d", "small"))
	refused("e", "", "small", "max 3")
}

// Many binds racing for the room of one node: exactly as many win as fit.
func TestRacingBindsNeverOvercommit(t *testing.T) {
	_, s := setup(t, Options{})
	ctx := context.Background()
	readyNode(t, s, "n", api.Amounts{MilliCPU: 1000}, 0, nil)
	const racers = 12
	for i := range racers {
		testdb.Must(s.Create(ctx, pods, "default", pod(fmt.Sprintf("p%d", i), `{"resources":{"milliCPU":300}}`)))
	}
	var wg sync.WaitGroup
	errs := make([]error, racers)
	for i := range racers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, errs[i] = s.Bind(ctx, "default", fmt.Sprintf("p%d", i), "n")
		}()
	}
	wg.Wait()
	won := 0
	for _, err := range errs {
		if err == nil {
			won++
		} else if !errors.Is(err, ErrConflict) {
			t.Fatal(err)
		}
	}
	all := testdb.Must(s.List(ctx, pods, "default"))
	if used := api.UsageOf("n", all.Items); won != 3 || used.MilliCPU != 900 || used.Pods != 3 {
		t.Fatalf("%d binds won, node holds %+v; want 3 and 900m", won, used)
	}
}
