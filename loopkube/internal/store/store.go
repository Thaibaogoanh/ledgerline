// Package store keeps loopkube's objects in loopdb.
//
//	kube_counter  id 1: the last resourceVersion handed out
//	              id 2: events up to this version have been compacted away
//	kube_objects  key, kind, namespace, rv, body (the object as JSON)
//	kube_events   rv, plural, namespace, type, body: one row per change
//
// Every write is one transaction that starts by bumping the counter:
//
//	BEGIN
//	UPDATE kube_counter SET rv = rv + 1 WHERE id = 1 RETURNING rv
//	... change kube_objects, conditionally ...
//	INSERT INTO kube_events (that rv, ...)
//	COMMIT
//
// Starting with a write makes loopdb hand the transaction its single
// writer slot at once, so writes are serialized and none can fail with
// 40001. Two updates of one object with the same expected resourceVersion
// therefore run one after the other, and the second finds the version
// changed: exactly one gets a conflict. And because the counter, the
// object and the event change together, a list read in one snapshot plus a
// watch from that list's version sees every change exactly once.
package store

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"sync"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/pg"
)

// Errors the API server turns into status codes.
var (
	ErrNotFound    = errors.New("not found")         // 404
	ErrExists      = errors.New("already exists")    // 409
	ErrConflict    = errors.New("conflict")          // 409
	ErrGone        = errors.New("gone")              // 410
	ErrInvalid     = errors.New("invalid")           // 422
	ErrForbidden   = errors.New("forbidden")         // 403
	ErrUnavailable = errors.New("store unavailable") // 503
)

type Options struct {
	DB pg.Config
	// MaxConns bounds open connections (default 8).
	MaxConns int
	// Retain is how many events are kept for watches (default 100000).
	// A watcher further behind gets ErrGone and must list again.
	Retain int64
}

type Store struct {
	opts Options
	sem  chan struct{}

	mu      sync.Mutex
	idle    []*pg.Conn
	changed chan struct{} // closed and replaced after every commit
}

func New(opts Options) *Store {
	if opts.MaxConns <= 0 {
		opts.MaxConns = 8
	}
	if opts.Retain <= 0 {
		opts.Retain = 100_000
	}
	return &Store{
		opts:    opts,
		sem:     make(chan struct{}, opts.MaxConns),
		changed: make(chan struct{}),
	}
}

func (s *Store) Close() {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, c := range s.idle {
		c.Close()
	}
	s.idle = nil
}

// with runs fn on a pooled connection. Any failure that is not an answer
// from the database (no connection, a dead one) becomes ErrUnavailable:
// the API server then says 503 rather than guessing.
func (s *Store) with(ctx context.Context, fn func(*pg.Conn) error) error {
	select {
	case s.sem <- struct{}{}:
	case <-ctx.Done():
		return unavailable(ctx.Err())
	}
	defer func() { <-s.sem }()
	s.mu.Lock()
	var c *pg.Conn
	if n := len(s.idle); n > 0 {
		c, s.idle = s.idle[n-1], s.idle[:n-1]
	}
	s.mu.Unlock()
	if c == nil {
		var err error
		if c, err = pg.Connect(ctx, s.opts.DB); err != nil {
			return unavailable(err)
		}
	}
	err := fn(c)
	if !c.Broken() && c.InTransaction() {
		// fn returned in the middle of a transaction (an error path that
		// skipped ROLLBACK): never hand such a session to the next caller.
		if _, rbErr := c.Exec(ctx, "ROLLBACK"); rbErr != nil {
			c.Close()
		}
	}
	if c.Broken() {
		c.Close()
	} else {
		s.mu.Lock()
		s.idle = append(s.idle, c)
		s.mu.Unlock()
	}
	var pgErr *pg.Error
	if err != nil && !errors.As(err, &pgErr) && !isStoreError(err) {
		return unavailable(err)
	}
	if errors.As(err, &pgErr) {
		// Connection-class and shutdown errors are unavailability too.
		if c := pgErr.Code; len(c) >= 2 && (c[:2] == "08" || c[:2] == "57" || c[:2] == "53") {
			return unavailable(err)
		}
	}
	return err
}

func isStoreError(err error) bool {
	for _, e := range []error{ErrNotFound, ErrExists, ErrConflict, ErrGone, ErrInvalid, ErrForbidden, ErrUnavailable} {
		if errors.Is(err, e) {
			return true
		}
	}
	return false
}

func unavailable(err error) error {
	return fmt.Errorf("%w: %v", ErrUnavailable, err)
}

const schema = `
CREATE TABLE kube_counter (id BIGINT PRIMARY KEY, rv BIGINT);
CREATE TABLE kube_objects (key TEXT PRIMARY KEY, kind TEXT, namespace TEXT, rv BIGINT, body TEXT);
CREATE TABLE kube_events (rv BIGINT PRIMARY KEY, plural TEXT, namespace TEXT, type TEXT, body TEXT)`

var tables = []string{"kube_counter", "kube_objects", "kube_events"}

// Migrate creates the tables (as `admin`, who becomes their owner) and
// grants `apiUser` exactly SELECT, INSERT, UPDATE and DELETE on them: the
// API server can neither drop them, nor grant anything, nor read any other
// table in the database.
func Migrate(ctx context.Context, admin pg.Config, apiUser string) error {
	c, err := pg.Connect(ctx, admin)
	if err != nil {
		return err
	}
	defer c.Close()
	for _, stmt := range splitStatements(schema) {
		if _, err := c.Exec(ctx, stmt); err != nil && !pg.IsCode(err, "42P07") {
			return fmt.Errorf("%s: %w", stmt, err)
		}
	}
	for _, row := range []int{1, 2} {
		if _, err := c.Exec(ctx, "INSERT INTO kube_counter VALUES ($1, 0) ON CONFLICT DO NOTHING", row); err != nil {
			return err
		}
	}
	for _, t := range tables {
		if _, err := c.Exec(ctx, fmt.Sprintf("GRANT SELECT, INSERT, UPDATE, DELETE ON %s TO %s", t, quoteIdent(apiUser))); err != nil {
			return fmt.Errorf("grant on %s: %w", t, err)
		}
	}
	return nil
}

func splitStatements(text string) []string {
	var out []string
	for _, s := range splitOn(text, ';') {
		if t := trim(s); t != "" {
			out = append(out, t)
		}
	}
	return out
}

func splitOn(s string, sep byte) []string {
	var out []string
	start := 0
	for i := 0; i < len(s); i++ {
		if s[i] == sep {
			out = append(out, s[start:i])
			start = i + 1
		}
	}
	return append(out, s[start:])
}

func trim(s string) string {
	for len(s) > 0 && (s[0] == ' ' || s[0] == '\n' || s[0] == '\t' || s[0] == '\r') {
		s = s[1:]
	}
	for len(s) > 0 && (s[len(s)-1] == ' ' || s[len(s)-1] == '\n' || s[len(s)-1] == '\t' || s[len(s)-1] == '\r') {
		s = s[:len(s)-1]
	}
	return s
}

// quoteIdent accepts only plain identifiers: a user name is never spliced
// into SQL unless it is one.
func quoteIdent(name string) string {
	for i, r := range name {
		ok := r == '_' || (r >= 'a' && r <= 'z') || (i > 0 && r >= '0' && r <= '9')
		if !ok {
			panic(fmt.Sprintf("store: %q is not a plain identifier", name))
		}
	}
	return name
}

// write runs fn inside a transaction that has already taken the next
// resourceVersion.
func (s *Store) write(ctx context.Context, fn func(c *pg.Conn, rv int64) error) error {
	err := s.with(ctx, func(c *pg.Conn) error {
		if _, err := c.Exec(ctx, "BEGIN"); err != nil {
			return err
		}
		r, err := c.Exec(ctx, "UPDATE kube_counter SET rv = rv + 1 WHERE id = 1 RETURNING rv")
		if err != nil {
			return err
		}
		if len(r.Rows) != 1 {
			c.Exec(ctx, "ROLLBACK")
			return unavailable(errors.New("kube_counter is missing: run migrate"))
		}
		rv, _ := strconv.ParseInt(*r.Rows[0][0], 10, 64)
		if err := fn(c, rv); err != nil {
			c.Exec(ctx, "ROLLBACK")
			return err
		}
		// If COMMIT's answer is lost, whether it happened is unknown: the
		// caller gets 503 and must read again, never a guess.
		_, err = c.Exec(ctx, "COMMIT")
		return err
	})
	if err == nil {
		s.mu.Lock()
		close(s.changed)
		s.changed = make(chan struct{})
		s.mu.Unlock()
	}
	return err
}

func newUID() string {
	b := make([]byte, 16)
	rand.Read(b)
	b[6] = b[6]&0x0f | 0x40 // version 4
	b[8] = b[8]&0x3f | 0x80 // variant
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[0:4], b[4:6], b[6:8], b[8:10], b[10:16])
}

func event(c *pg.Conn, ctx context.Context, rv int64, res api.Resource, typ string, obj *api.Object) error {
	body, err := json.Marshal(obj)
	if err != nil {
		return err
	}
	_, err = c.Exec(ctx, "INSERT INTO kube_events VALUES ($1, $2, $3, $4, $5)",
		rv, res.Plural, obj.Metadata.Namespace, typ, string(body))
	return err
}

func checkScope(res api.Resource, namespace string) error {
	if res.Namespaced {
		if err := api.ValidNamespace(namespace); err != nil {
			return fmt.Errorf("%w: %v", ErrInvalid, err)
		}
	} else if namespace != "" {
		return fmt.Errorf("%w: %s are not namespaced", ErrInvalid, res.Plural)
	}
	return nil
}

// Create stores a new object. Server-owned fields are set here, whatever
// the request said: uid, resourceVersion, generation, creationTimestamp.
func (s *Store) Create(ctx context.Context, res api.Resource, namespace string, obj *api.Object) (*api.Object, error) {
	if err := checkScope(res, namespace); err != nil {
		return nil, err
	}
	if err := api.ValidName(obj.Metadata.Name); err != nil {
		return nil, fmt.Errorf("%w: %v", ErrInvalid, err)
	}
	if obj.Metadata.Namespace != "" && obj.Metadata.Namespace != namespace {
		return nil, fmt.Errorf("%w: the object's namespace does not match the URL", ErrInvalid)
	}
	if err := validateObject(res, obj); err != nil {
		return nil, err
	}
	// A stateful set's name becomes part of its pods' names and volume
	// names ("data-<set>-<i>"), which are DNS labels.
	if res.Plural == "statefulsets" && (api.ValidNamespace(obj.Metadata.Name) != nil || len(obj.Metadata.Name) > 50) {
		return nil, fmt.Errorf("%w: a stateful set's name must be a DNS label of at most 50 characters", ErrInvalid)
	}
	out := *obj
	out.APIVersion, out.Kind = api.APIVersion, res.Kind
	out.Metadata.Namespace = namespace
	out.Metadata.UID = newUID()
	out.Metadata.Generation = 1
	out.Metadata.CreationTimestamp = time.Now().UTC().Format(time.RFC3339)
	key := api.Key(res.Plural, namespace, out.Metadata.Name)
	err := s.write(ctx, func(c *pg.Conn, rv int64) error {
		if err := portFree(ctx, c, res, key, &out); err != nil {
			return err
		}
		out.Metadata.ResourceVersion = strconv.FormatInt(rv, 10)
		body, err := json.Marshal(&out)
		if err != nil {
			return err
		}
		r, err := c.Exec(ctx, "INSERT INTO kube_objects VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING rv",
			key, res.Kind, namespace, rv, string(body))
		if err != nil {
			return err
		}
		if len(r.Rows) == 0 {
			return fmt.Errorf("%w: %s %q", ErrExists, res.Kind, out.Metadata.Name)
		}
		return event(c, ctx, rv, res, "ADDED", &out)
	})
	if err != nil {
		return nil, err
	}
	return &out, nil
}

func load(ctx context.Context, c *pg.Conn, key string) (*api.Object, error) {
	r, err := c.Exec(ctx, "SELECT body FROM kube_objects WHERE key = $1", key)
	if err != nil {
		return nil, err
	}
	if len(r.Rows) == 0 {
		return nil, ErrNotFound
	}
	var obj api.Object
	if err := json.Unmarshal([]byte(*r.Rows[0][0]), &obj); err != nil {
		return nil, fmt.Errorf("stored object %s is corrupt: %v", key, err)
	}
	return &obj, nil
}

func (s *Store) Get(ctx context.Context, res api.Resource, namespace, name string) (*api.Object, error) {
	if err := checkScope(res, namespace); err != nil {
		return nil, err
	}
	var obj *api.Object
	err := s.with(ctx, func(c *pg.Conn) error {
		var err error
		obj, err = load(ctx, c, api.Key(res.Plural, namespace, name))
		return err
	})
	if errors.Is(err, ErrNotFound) {
		return nil, fmt.Errorf("%w: %s %q", ErrNotFound, res.Kind, name)
	}
	return obj, err
}

// List reads a collection (one namespace, or all with namespace "") and
// the resourceVersion it reflects, in one snapshot.
func (s *Store) List(ctx context.Context, res api.Resource, namespace string) (*api.List, error) {
	if namespace != "" {
		if err := checkScope(res, namespace); err != nil {
			return nil, err
		}
	}
	prefix := res.Plural + "/"
	if namespace != "" {
		prefix += namespace + "/"
	}
	list := &api.List{Items: []*api.Object{}}
	err := s.with(ctx, func(c *pg.Conn) error {
		if _, err := c.Exec(ctx, "BEGIN"); err != nil {
			return err
		}
		defer c.Exec(ctx, "COMMIT")
		r, err := c.Exec(ctx, "SELECT rv FROM kube_counter WHERE id = 1")
		if err != nil {
			return err
		}
		list.ResourceVersion = *r.Rows[0][0]
		list.Items, err = loadRange(ctx, c, prefix)
		return err
	})
	if err != nil {
		return nil, err
	}
	return list, nil
}

// validateObject checks what a create or a (non-status) update writes: the
// spec, and a Secret's keys. Errors never quote a Secret's values.
func validateObject(res api.Resource, obj *api.Object) error {
	if err := validateSpec(res, obj.Spec); err != nil {
		return err
	}
	if res.Plural == "secrets" {
		if err := api.ValidSecretData(obj.Data); err != nil {
			return fmt.Errorf("%w: %v", ErrInvalid, err)
		}
	} else if len(obj.Data) > 0 {
		return fmt.Errorf("%w: only a Secret has data", ErrInvalid)
	}
	return nil
}

// portFree: a service's port is unique in the cluster (every service
// listens on the same service IP of each node). Checked inside the write
// transaction, which loopdb runs one at a time, so two creates cannot both
// take a port.
func portFree(ctx context.Context, c *pg.Conn, res api.Resource, key string, obj *api.Object) error {
	if res.Plural != "services" {
		return nil
	}
	want, err := api.Decode[api.ServiceSpec](obj.Spec)
	if err != nil {
		return err
	}
	all, err := loadRange(ctx, c, "services/")
	if err != nil {
		return err
	}
	for _, o := range all {
		other, err := api.Decode[api.ServiceSpec](o.Spec)
		if err == nil && other.Port == want.Port && api.Key("services", o.Metadata.Namespace, o.Metadata.Name) != key {
			return fmt.Errorf("%w: port %d is taken by service %s/%s", ErrConflict, want.Port, o.Metadata.Namespace, o.Metadata.Name)
		}
	}
	return nil
}

// validateSpec checks the specs of the kinds loopkube itself acts on.
func validateSpec(res api.Resource, spec json.RawMessage) error {
	var err error
	switch res.Plural {
	case "pods":
		var ps api.PodSpec
		if ps, err = api.Decode[api.PodSpec](spec); err == nil {
			err = ps.Validate()
		}
	case "replicasets":
		var rs api.ReplicaSetSpec
		if rs, err = api.Decode[api.ReplicaSetSpec](spec); err == nil {
			err = rs.Validate()
		}
	case "jobs":
		var js api.JobSpec
		if js, err = api.Decode[api.JobSpec](spec); err == nil {
			err = js.Validate()
		}
	case "statefulsets":
		var ss api.StatefulSetSpec
		if ss, err = api.Decode[api.StatefulSetSpec](spec); err == nil {
			err = ss.Validate()
		}
	case "services":
		var svc api.ServiceSpec
		if svc, err = api.Decode[api.ServiceSpec](spec); err == nil {
			err = svc.Validate()
		}
	case "endpoints":
		var ep api.EndpointsSpec
		if ep, err = api.Decode[api.EndpointsSpec](spec); err == nil {
			err = ep.Validate()
		}
	}
	if err != nil {
		return fmt.Errorf("%w: %v", ErrInvalid, err)
	}
	return nil
}

// Guard decides, inside the write transaction and on the stored object,
// whether a change may go ahead. Checking before the transaction would
// leave a gap in which the object could change (time of check, time of
// use).
type Guard func(stored *api.Object) error

// Update replaces an object if its resourceVersion is still the one the
// caller read. With status false it changes spec, labels, annotations,
// owner references and data, and keeps the stored status; with status
// true (the /status subresource) it changes only the status. generation
// counts spec changes, so a controller can tell whether its status
// reflects the latest spec.
func (s *Store) Update(ctx context.Context, res api.Resource, namespace string, obj *api.Object, status bool) (*api.Object, error) {
	return s.UpdateIf(ctx, res, namespace, obj, status, nil)
}

// UpdateIf is Update with a guard run on the stored object first.
func (s *Store) UpdateIf(ctx context.Context, res api.Resource, namespace string, obj *api.Object, status bool, guard Guard) (*api.Object, error) {
	if err := checkScope(res, namespace); err != nil {
		return nil, err
	}
	if !status {
		if err := validateObject(res, obj); err != nil {
			return nil, err
		}
	}
	if obj.Metadata.ResourceVersion == "" {
		return nil, fmt.Errorf("%w: metadata.resourceVersion is required to update", ErrInvalid)
	}
	key := api.Key(res.Plural, namespace, obj.Metadata.Name)
	var out *api.Object
	err := s.write(ctx, func(c *pg.Conn, rv int64) error {
		old, err := load(ctx, c, key)
		if err != nil {
			return err
		}
		// Rights first: a caller without them learns nothing, not even
		// whether its version is current.
		if guard != nil {
			if err := guard(old); err != nil {
				return err
			}
		}
		if old.Metadata.ResourceVersion != obj.Metadata.ResourceVersion {
			return fmt.Errorf("%w: %s %q was changed (version %s, not %s); read it again",
				ErrConflict, res.Kind, obj.Metadata.Name, old.Metadata.ResourceVersion, obj.Metadata.ResourceVersion)
		}
		if obj.Metadata.UID != "" && obj.Metadata.UID != old.Metadata.UID {
			return fmt.Errorf("%w: uid does not match: this is a different object with the same name", ErrConflict)
		}
		next := *old
		if status {
			next.Status = obj.Status
		} else {
			if err := portFree(ctx, c, res, key, obj); err != nil {
				return err
			}
			next.Spec = obj.Spec
			next.Data = obj.Data
			next.Metadata.Labels = obj.Metadata.Labels
			next.Metadata.Annotations = obj.Metadata.Annotations
			next.Metadata.OwnerReferences = obj.Metadata.OwnerReferences
			if !api.SameJSON(old.Spec, obj.Spec) {
				next.Metadata.Generation++
			}
		}
		next.Metadata.ResourceVersion = strconv.FormatInt(rv, 10)
		body, err := json.Marshal(&next)
		if err != nil {
			return err
		}
		if _, err := c.Exec(ctx, "UPDATE kube_objects SET rv = $1, body = $2 WHERE key = $3", rv, string(body), key); err != nil {
			return err
		}
		out = &next
		return event(c, ctx, rv, res, "MODIFIED", &next)
	})
	if errors.Is(err, ErrNotFound) {
		return nil, fmt.Errorf("%w: %s %q", ErrNotFound, res.Kind, obj.Metadata.Name)
	}
	return out, err
}

// Delete removes an object; with a non-empty resourceVersion, only if the
// object is still at that version. The DELETED event carries the object
// as it was, with the delete's own resourceVersion.
func (s *Store) Delete(ctx context.Context, res api.Resource, namespace, name, resourceVersion string) (*api.Object, error) {
	if err := checkScope(res, namespace); err != nil {
		return nil, err
	}
	key := api.Key(res.Plural, namespace, name)
	var out *api.Object
	err := s.write(ctx, func(c *pg.Conn, rv int64) error {
		old, err := load(ctx, c, key)
		if err != nil {
			return err
		}
		if resourceVersion != "" && old.Metadata.ResourceVersion != resourceVersion {
			return fmt.Errorf("%w: %s %q is at version %s, not %s", ErrConflict, res.Kind, name, old.Metadata.ResourceVersion, resourceVersion)
		}
		if _, err := c.Exec(ctx, "DELETE FROM kube_objects WHERE key = $1", key); err != nil {
			return err
		}
		old.Metadata.ResourceVersion = strconv.FormatInt(rv, 10)
		out = old
		return event(c, ctx, rv, res, "DELETED", old)
	})
	if errors.Is(err, ErrNotFound) {
		return nil, fmt.Errorf("%w: %s %q", ErrNotFound, res.Kind, name)
	}
	return out, err
}

// Bind sets a pod's spec.nodeName, only if it has none yet (of two
// schedulers binding the same pod, exactly one wins) and only if the pod
// fits the node as stored now: api.Fit runs here, inside the write
// transaction, on the node and on every pod bound to it. Writes are
// serialized (see the package comment), so two binds racing for the last
// room on a node cannot both pass: the second sees the first. A scheduler
// is free to be wrong; the store is not.
func (s *Store) Bind(ctx context.Context, namespace, name, node string) (*api.Object, error) {
	res, _ := api.ResourceByPlural("pods")
	if err := checkScope(res, namespace); err != nil {
		return nil, err
	}
	if err := api.ValidName(node); err != nil {
		return nil, fmt.Errorf("%w: node: %v", ErrInvalid, err)
	}
	key := api.Key("pods", namespace, name)
	var out *api.Object
	err := s.write(ctx, func(c *pg.Conn, rv int64) error {
		pod, err := load(ctx, c, key)
		if err != nil {
			return err
		}
		spec := map[string]any{}
		if len(pod.Spec) > 0 {
			if err := json.Unmarshal(pod.Spec, &spec); err != nil {
				return fmt.Errorf("%w: pod spec is not an object", ErrInvalid)
			}
		}
		if current, _ := spec["nodeName"].(string); current != "" {
			return fmt.Errorf("%w: pod %q is already bound to %q", ErrConflict, name, current)
		}
		if err := s.fits(ctx, c, pod, node); err != nil {
			return err
		}
		spec["nodeName"] = node
		raw, _ := json.Marshal(spec)
		pod.Spec = raw
		// The scheduler's "why it waits" no longer holds once it is bound.
		if st, err := api.Decode[api.PodStatus](pod.Status); err == nil && st.Reason == "Unschedulable" {
			st.Reason, st.Message = "", ""
			pod.Status = api.Encode(st)
		}
		pod.Metadata.ResourceVersion = strconv.FormatInt(rv, 10)
		body, _ := json.Marshal(pod)
		if _, err := c.Exec(ctx, "UPDATE kube_objects SET rv = $1, body = $2 WHERE key = $3", rv, string(body), key); err != nil {
			return err
		}
		out = pod
		return event(c, ctx, rv, res, "MODIFIED", pod)
	})
	if errors.Is(err, ErrNotFound) {
		return nil, fmt.Errorf("%w: pod %q", ErrNotFound, name)
	}
	return out, err
}

// fits runs api.Fit on the stored node and the stored pods.
func (s *Store) fits(ctx context.Context, c *pg.Conn, pod *api.Object, node string) error {
	n, err := load(ctx, c, api.Key("nodes", "", node))
	if errors.Is(err, ErrNotFound) {
		return fmt.Errorf("%w: node %q does not exist", ErrConflict, node)
	}
	if err != nil {
		return err
	}
	spec, err := api.Decode[api.PodSpec](pod.Spec)
	if err != nil {
		return fmt.Errorf("%w: %v", ErrInvalid, err)
	}
	pods, err := loadRange(ctx, c, "pods/")
	if err != nil {
		return err
	}
	if _, err := api.Fit(n, pods, &spec); err != nil {
		var m *api.Misfit
		if errors.As(err, &m) {
			return fmt.Errorf("%w: pod %q does not fit: %v", ErrConflict, pod.Metadata.Name, err)
		}
		return fmt.Errorf("%w: node %q: %v", ErrInvalid, node, err)
	}
	return nil
}

// loadRange reads the objects whose keys start with prefix, which ends
// in '/'. Keys of a collection sort between prefix and prefix with its
// last byte ('/') replaced by the next one ('0').
func loadRange(ctx context.Context, c *pg.Conn, prefix string) ([]*api.Object, error) {
	end := prefix[:len(prefix)-1] + "0"
	r, err := c.Exec(ctx, "SELECT body FROM kube_objects WHERE key >= $1 AND key < $2 ORDER BY key", prefix, end)
	if err != nil {
		return nil, err
	}
	out := make([]*api.Object, 0, len(r.Rows))
	for _, row := range r.Rows {
		var obj api.Object
		if err := json.Unmarshal([]byte(*row[0]), &obj); err != nil {
			return nil, err
		}
		out = append(out, &obj)
	}
	return out, nil
}

// watchBatch bounds the events one answer carries.
const watchBatch = 500

// Watch returns the changes to a collection after resourceVersion since,
// waiting up to timeout for the first one. With no change in time, it
// returns no events and the version to continue from. A version older than
// the retained events gives ErrGone: list again, then watch from the
// list's version.
func (s *Store) Watch(ctx context.Context, res api.Resource, namespace string, since int64, timeout time.Duration) (*api.WatchResult, error) {
	deadline := time.Now().Add(timeout)
	for {
		s.mu.Lock()
		changed := s.changed
		s.mu.Unlock()
		result, next, err := s.scan(ctx, res, namespace, since)
		if err != nil {
			return nil, err
		}
		if len(result.Events) > 0 {
			return result, nil
		}
		since = next
		wait := time.Until(deadline)
		if wait <= 0 {
			return result, nil
		}
		// Woken by a commit of this API server; the timer also catches
		// writes made by any other API server on the same database.
		timer := time.NewTimer(min(wait, time.Second))
		select {
		case <-changed:
		case <-timer.C:
		case <-ctx.Done():
			timer.Stop()
			return result, nil
		}
		timer.Stop()
	}
}

func (s *Store) scan(ctx context.Context, res api.Resource, namespace string, since int64) (*api.WatchResult, int64, error) {
	result := &api.WatchResult{Events: []api.Event{}}
	next := since
	err := s.with(ctx, func(c *pg.Conn) error {
		if _, err := c.Exec(ctx, "BEGIN"); err != nil {
			return err
		}
		defer c.Exec(ctx, "COMMIT")
		r, err := c.Exec(ctx, "SELECT id, rv FROM kube_counter ORDER BY id")
		if err != nil {
			return err
		}
		if len(r.Rows) != 2 {
			return unavailable(errors.New("kube_counter is missing: run migrate"))
		}
		current, _ := strconv.ParseInt(*r.Rows[0][1], 10, 64)
		compacted, _ := strconv.ParseInt(*r.Rows[1][1], 10, 64)
		if since < compacted {
			return fmt.Errorf("%w: events up to version %d were compacted; list again", ErrGone, compacted)
		}
		if since > current {
			return fmt.Errorf("%w: version %d is in the future (newest is %d)", ErrInvalid, since, current)
		}
		r, err = c.Exec(ctx, "SELECT rv, plural, namespace, type, body FROM kube_events WHERE rv > $1 ORDER BY rv LIMIT $2", since, watchBatch)
		if err != nil {
			return err
		}
		for _, row := range r.Rows {
			rv, _ := strconv.ParseInt(*row[0], 10, 64)
			next = rv
			if *row[1] != res.Plural || (namespace != "" && *row[2] != namespace) {
				continue
			}
			var obj api.Object
			if err := json.Unmarshal([]byte(*row[4]), &obj); err != nil {
				return err
			}
			result.Events = append(result.Events, api.Event{Type: *row[3], Object: &obj})
		}
		if len(r.Rows) < watchBatch {
			// Everything up to the counter was seen in this snapshot.
			next = current
		}
		return nil
	})
	if err != nil {
		return nil, 0, err
	}
	result.ResourceVersion = strconv.FormatInt(next, 10)
	return result, next, nil
}

// Compact deletes all but the newest Retain events.
func (s *Store) Compact(ctx context.Context) error {
	return s.with(ctx, func(c *pg.Conn) error {
		if _, err := c.Exec(ctx, "BEGIN"); err != nil {
			return err
		}
		// A write first, as everywhere: the writer slot, no 40001.
		r, err := c.Exec(ctx, "UPDATE kube_counter SET rv = rv WHERE id = 2 RETURNING rv")
		if err != nil {
			c.Exec(ctx, "ROLLBACK")
			return err
		}
		compacted, _ := strconv.ParseInt(*r.Rows[0][0], 10, 64)
		r, err = c.Exec(ctx, "SELECT rv FROM kube_counter WHERE id = 1")
		if err != nil {
			c.Exec(ctx, "ROLLBACK")
			return err
		}
		current, _ := strconv.ParseInt(*r.Rows[0][0], 10, 64)
		upTo := current - s.opts.Retain
		if upTo <= compacted {
			_, err := c.Exec(ctx, "ROLLBACK")
			return err
		}
		if _, err := c.Exec(ctx, "DELETE FROM kube_events WHERE rv <= $1", upTo); err != nil {
			c.Exec(ctx, "ROLLBACK")
			return err
		}
		if _, err := c.Exec(ctx, "UPDATE kube_counter SET rv = $1 WHERE id = 2", upTo); err != nil {
			c.Exec(ctx, "ROLLBACK")
			return err
		}
		_, err = c.Exec(ctx, "COMMIT")
		return err
	})
}
