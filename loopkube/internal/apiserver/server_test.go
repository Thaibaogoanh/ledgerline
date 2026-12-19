package apiserver

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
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

type fixture struct {
	t     *testing.T
	db    *testdb.DB
	store *store.Store
	url   string
}

func setup(t *testing.T, opts store.Options) *fixture {
	t.Helper()
	db := testdb.Start(t, admin, kube)
	ctx := context.Background()
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: admin.Name, Password: admin.Password}, kube.Name); err != nil {
		t.Fatal(err)
	}
	opts.DB = pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}
	st := store.New(opts)
	t.Cleanup(st.Close)
	ts := httptest.NewServer(New(st))
	t.Cleanup(ts.Close)
	return &fixture{t: t, db: db, store: st, url: ts.URL}
}

// do sends a request and returns the status and body.
func (f *fixture) do(method, path, body string) (int, []byte) {
	f.t.Helper()
	var r io.Reader
	if body != "" {
		r = strings.NewReader(body)
	}
	req, _ := http.NewRequest(method, f.url+path, r)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		f.t.Fatal(err)
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(resp.Body)
	if ct := resp.Header.Get("Content-Type"); ct != "application/json" && path != "/healthz" {
		f.t.Errorf("%s %s: Content-Type %q", method, path, ct)
	}
	return resp.StatusCode, b
}

func (f *fixture) expect(method, path, body string, want int) []byte {
	f.t.Helper()
	code, b := f.do(method, path, body)
	if code != want {
		f.t.Fatalf("%s %s: %d %s, want %d", method, path, code, b, want)
	}
	if code >= 400 {
		var st api.Status
		if err := json.Unmarshal(b, &st); err != nil || st.Code != code || st.Reason == "" {
			f.t.Fatalf("%s %s: error body is not a Status: %s", method, path, b)
		}
	}
	return b
}

func obj(t *testing.T, b []byte) *api.Object {
	t.Helper()
	var o api.Object
	if err := json.Unmarshal(b, &o); err != nil {
		t.Fatalf("%v: %s", err, b)
	}
	return &o
}

func mustJSON(v any) string {
	b, _ := json.Marshal(v)
	return string(b)
}

func TestRoutesAndStatusCodes(t *testing.T) {
	f := setup(t, store.Options{})
	const base = "/api/v1/namespaces/default/pods"

	f.expect("GET", "/healthz", "", 200)
	created := obj(t, f.expect("POST", base, `{"metadata":{"name":"web"},"spec":{"image":"nginx"}}`, 201))
	if created.Kind != "Pod" || created.Metadata.ResourceVersion == "" || created.Metadata.UID == "" {
		t.Fatalf("created: %+v", created)
	}
	f.expect("POST", base, `{"metadata":{"name":"web"},"spec":{"image":"i"}}`, 409)
	f.expect("POST", base, `{"metadata":{"name":"Not_Valid"},"spec":{"image":"i"}}`, 422)
	f.expect("POST", base, `{"metadata":{"name":"x"},"bogus":1}`, 400) // unknown field
	f.expect("POST", base, `{"metadata":`, 400)
	f.expect("POST", base, `{"metadata":{"name":"x"},"spec":{"image":"i"}}`+strings.Repeat(" ", 2<<20), 413) // too big
	f.expect("POST", base, `{"metadata":{"name":"x"},"spec":{"image":"i"}} {}`, 400)                         // two values

	// Scope rules.
	f.expect("POST", "/api/v1/pods", `{"metadata":{"name":"x"},"spec":{"image":"i"}}`, 404)                     // needs a namespace
	f.expect("GET", "/api/v1/pods/web", "", 404)                                                                // ditto
	f.expect("POST", "/api/v1/namespaces/default/nodes", `{"metadata":{"name":"n"},"spec":{"image":"i"}}`, 404) // not namespaced
	f.expect("POST", "/api/v1/nodes", `{"metadata":{"name":"node-1"},"spec":{"image":"i"}}`, 201)
	f.expect("GET", "/api/v1/nodes/node-1", "", 200)
	f.expect("GET", "/api/v1/widgets", "", 404)
	f.expect("GET", "/api/v1/namespaces/default/widgets/x", "", 404)

	// List: in a namespace and across all.
	f.expect("POST", "/api/v1/namespaces/other/pods", `{"metadata":{"name":"web"},"spec":{"image":"i"}}`, 201)
	var l api.List
	json.Unmarshal(f.expect("GET", base, "", 200), &l)
	if len(l.Items) != 1 || l.ResourceVersion == "" {
		t.Fatalf("list default: %+v", l)
	}
	json.Unmarshal(f.expect("GET", "/api/v1/pods", "", 200), &l)
	if len(l.Items) != 2 {
		t.Fatalf("list all: %d", len(l.Items))
	}

	got := obj(t, f.expect("GET", base+"/web", "", 200))
	f.expect("GET", base+"/missing", "", 404)

	// PUT: name must match the URL; a stale version is 409.
	got.Spec = json.RawMessage(`{"image":"nginx:2"}`)
	f.expect("PUT", base+"/other-name", mustJSON(got), 422)
	wrongNS := *got
	wrongNS.Metadata.Namespace = "other"
	f.expect("PUT", base+"/web", mustJSON(&wrongNS), 422)
	updated := obj(t, f.expect("PUT", base+"/web", mustJSON(got), 200))
	if updated.Metadata.Generation != 2 {
		t.Fatalf("generation after spec change: %d", updated.Metadata.Generation)
	}
	f.expect("PUT", base+"/web", mustJSON(got), 409)

	// /status changes only the status.
	updated.Status = json.RawMessage(`{"phase":"Running"}`)
	updated.Spec = json.RawMessage(`{"image":"sneaky"}`)
	st := obj(t, f.expect("PUT", base+"/web/status", mustJSON(updated), 200))
	if !api.SameJSON(st.Spec, json.RawMessage(`{"image":"nginx:2"}`)) || string(st.Status) != `{"phase":"Running"}` {
		t.Fatalf("after /status: spec %s status %s", st.Spec, st.Status)
	}

	// /binding: once, and only to a node the pod fits (node-1 has no
	// status, so it is not Ready).
	f.expect("POST", "/api/v1/nodes", `{"metadata":{"name":"node-ok"},"status":{"ready":true}}`, 201)
	f.expect("POST", base+"/web/binding", `{"target":"node-1"}`, 409)
	bound := obj(t, f.expect("POST", base+"/web/binding", `{"target":"node-ok"}`, 200))
	if !strings.Contains(string(bound.Spec), `"nodeName":"node-ok"`) {
		t.Fatalf("after binding: %s", bound.Spec)
	}
	f.expect("POST", base+"/web/binding", `{"target":"node-ok"}`, 409)
	f.expect("POST", base+"/missing/binding", `{"target":"node-ok"}`, 404)

	// Delete, with and without a precondition.
	f.expect("DELETE", base+"/web?resourceVersion=1", "", 409)
	f.expect("DELETE", base+"/web?resourceVersion="+bound.Metadata.ResourceVersion, "", 200)
	f.expect("DELETE", base+"/web", "", 404)

	// Watch from the first list sees the changes in order.
	var w api.WatchResult
	json.Unmarshal(f.expect("GET", "/api/v1/watch/pods?namespace=default&resourceVersion=0&timeoutSeconds=0", "", 200), &w)
	var types []string
	for _, e := range w.Events {
		types = append(types, e.Type)
	}
	if strings.Join(types, " ") != "ADDED MODIFIED MODIFIED MODIFIED DELETED" {
		t.Fatalf("watch events: %v", types)
	}
	f.expect("GET", "/api/v1/watch/pods", "", 400) // no resourceVersion
	f.expect("GET", "/api/v1/watch/pods?resourceVersion=abc", "", 400)
	f.expect("GET", "/api/v1/watch/pods?resourceVersion=-1", "", 400)
	f.expect("GET", "/api/v1/watch/pods?resourceVersion=0&timeoutSeconds=-1", "", 400)
	f.expect("GET", "/api/v1/watch/pods?resourceVersion=999999", "", 422)
	f.expect("GET", "/api/v1/watch/widgets?resourceVersion=0", "", 404)
}

// The plan's evidence at the HTTP level: two concurrent PUTs carrying the
// same resourceVersion get exactly one 409.
func TestConcurrentPutsExactlyOne409(t *testing.T) {
	f := setup(t, store.Options{})
	const path = "/api/v1/namespaces/default/services/svc"
	cur := obj(t, f.expect("POST", "/api/v1/namespaces/default/services", `{"metadata":{"name":"svc"},"spec":{"selector":{"app":"x"},"port":1000}}`, 201))
	for round := range 30 {
		var wg sync.WaitGroup
		codes := make([]int, 2)
		bodies := make([][]byte, 2)
		for i := range 2 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				o := *cur
				o.Spec = json.RawMessage(fmt.Sprintf(`{"selector":{"app":"x"},"port":%d}`, round*2+i+1))
				req, _ := http.NewRequest("PUT", f.url+path, bytes.NewReader([]byte(mustJSON(&o))))
				resp, err := http.DefaultClient.Do(req)
				if err != nil {
					t.Error(err)
					return
				}
				defer resp.Body.Close()
				codes[i] = resp.StatusCode
				bodies[i], _ = io.ReadAll(resp.Body)
			}()
		}
		wg.Wait()
		ok, conflict := 0, 0
		for i, c := range codes {
			switch c {
			case 200:
				ok++
				cur = obj(t, bodies[i])
			case 409:
				conflict++
			default:
				t.Fatalf("round %d: %d %s", round, c, bodies[i])
			}
		}
		if ok != 1 || conflict != 1 {
			t.Fatalf("round %d: codes %v", round, codes)
		}
	}
}

func TestGoneAfterCompaction(t *testing.T) {
	f := setup(t, store.Options{Retain: 3})
	for i := range 10 {
		f.expect("POST", "/api/v1/namespaces/default/pods", fmt.Sprintf(`{"metadata":{"name":"p%d"},"spec":{"image":"i"}}`, i), 201)
	}
	if err := f.store.Compact(context.Background()); err != nil {
		t.Fatal(err)
	}
	f.expect("GET", "/api/v1/watch/pods?resourceVersion=2", "", 410)
}

// With loopdb down, reads answer 503, not data from some cache; the error
// does not leak database detail.
func TestUnavailableIs503(t *testing.T) {
	f := setup(t, store.Options{})
	f.expect("POST", "/api/v1/namespaces/default/secrets", `{"metadata":{"name":"s"},"data":{"k":"c2VjcmV0"}}`, 201)
	f.expect("GET", "/api/v1/namespaces/default/secrets/s", "", 200)
	f.db.Stop()
	for _, path := range []string{
		"/api/v1/namespaces/default/secrets/s",
		"/api/v1/namespaces/default/secrets",
		"/api/v1/watch/secrets?resourceVersion=0&timeoutSeconds=1",
	} {
		b := f.expect("GET", path, "", 503)
		if strings.Contains(string(b), "c2VjcmV0") || strings.Contains(string(b), "127.0.0.1") {
			t.Fatalf("503 body leaks: %s", b)
		}
	}
	f.db.Restart()
	f.expect("GET", "/api/v1/namespaces/default/secrets/s", "", 200)
}

// timeoutSeconds is capped: a client cannot hold a connection longer than
// MaxWatch.
func TestWatchTimeoutIsCapped(t *testing.T) {
	db := testdb.Start(t, admin, kube)
	ctx := context.Background()
	if err := store.Migrate(ctx, pg.Config{Addr: db.Addr, User: admin.Name, Password: admin.Password}, kube.Name); err != nil {
		t.Fatal(err)
	}
	st := store.New(store.Options{DB: pg.Config{Addr: db.Addr, User: kube.Name, Password: kube.Password}})
	defer st.Close()
	srv := New(st)
	srv.MaxWatch = 300 * time.Millisecond
	ts := httptest.NewServer(srv)
	defer ts.Close()
	t0 := time.Now()
	resp, err := http.Get(ts.URL + "/api/v1/watch/pods?resourceVersion=0&timeoutSeconds=3600")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if d := time.Since(t0); resp.StatusCode != 200 || d > 3*time.Second {
		t.Fatalf("capped watch: %d after %v", resp.StatusCode, d)
	}
}
