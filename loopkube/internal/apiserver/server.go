// Package apiserver is loopkube's REST API over the store.
//
//	GET    /api/v1/{plural}                                  list (all namespaces)
//	GET    /api/v1/namespaces/{ns}/{plural}                  list
//	POST   /api/v1/namespaces/{ns}/{plural}                  create
//	GET    /api/v1/namespaces/{ns}/{plural}/{name}           read
//	PUT    /api/v1/namespaces/{ns}/{plural}/{name}           update (spec, metadata)
//	PUT    /api/v1/namespaces/{ns}/{plural}/{name}/status    update status only
//	DELETE /api/v1/namespaces/{ns}/{plural}/{name}[?resourceVersion=N]
//	POST   /api/v1/namespaces/{ns}/pods/{name}/binding       {"target": "node-1"}
//	GET    /api/v1/watch/{plural}?resourceVersion=N[&namespace=ns][&timeoutSeconds=T]
//
// Cluster-scoped kinds (nodes) drop the /namespaces/{ns} part.
//
// Every answer comes from the database at the moment it is asked: there is
// no cache, so when loopdb is down the answer is 503, never stale data.
package apiserver

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"strconv"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/store"
)

type Server struct {
	store *store.Store
	mux   *http.ServeMux
	// MaxWatch caps timeoutSeconds of a watch (default 60 s).
	MaxWatch time.Duration
	// Tokens authenticates requests. Nil means no authentication: every
	// caller is admin. Only for tests and --insecure-no-auth.
	Tokens *Tokens
}

func New(s *store.Store) *Server {
	srv := &Server{store: s, mux: http.NewServeMux(), MaxWatch: 60 * time.Second}
	m := srv.mux
	m.HandleFunc("GET /api/v1/watch/{plural}", srv.watch)
	m.HandleFunc("GET /api/v1/{plural}", srv.list)
	m.HandleFunc("POST /api/v1/{plural}", srv.create)
	m.HandleFunc("GET /api/v1/{plural}/{name}", srv.get)
	m.HandleFunc("PUT /api/v1/{plural}/{name}", srv.update)
	m.HandleFunc("PUT /api/v1/{plural}/{name}/status", srv.updateStatus)
	m.HandleFunc("DELETE /api/v1/{plural}/{name}", srv.delete)
	m.HandleFunc("GET /api/v1/namespaces/{ns}/{plural}", srv.list)
	m.HandleFunc("POST /api/v1/namespaces/{ns}/{plural}", srv.create)
	m.HandleFunc("GET /api/v1/namespaces/{ns}/{plural}/{name}", srv.get)
	m.HandleFunc("PUT /api/v1/namespaces/{ns}/{plural}/{name}", srv.update)
	m.HandleFunc("PUT /api/v1/namespaces/{ns}/{plural}/{name}/status", srv.updateStatus)
	m.HandleFunc("DELETE /api/v1/namespaces/{ns}/{plural}/{name}", srv.delete)
	m.HandleFunc("POST /api/v1/namespaces/{ns}/pods/{name}/binding", srv.bind)
	m.HandleFunc("GET /healthz", func(w http.ResponseWriter, r *http.Request) { w.Write([]byte("ok\n")) })
	return srv
}

func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	id := Admin
	if s.Tokens != nil && r.URL.Path != "/healthz" {
		var ok bool
		if id, ok = s.Tokens.authenticate(r); !ok {
			w.Header().Set("WWW-Authenticate", `Bearer realm="loopkube"`)
			fail(w, http.StatusUnauthorized, "Unauthorized", "a valid bearer token is required")
			return
		}
	}
	s.mux.ServeHTTP(w, r.WithContext(context.WithValue(r.Context(), identityKey{}, id)))
}

// allow checks the caller's rights; on refusal it has answered 403.
func allow(w http.ResponseWriter, r *http.Request, verb string, res api.Resource, name string) (store.Guard, bool) {
	guard, err := authorize(identityOf(r.Context()), verb, res, name)
	if err != nil {
		failStore(w, err)
		return nil, false
	}
	return guard, true
}

// resource checks the URL: a known plural, with or without a namespace as
// its kind requires.
func resource(w http.ResponseWriter, r *http.Request) (api.Resource, string, bool) {
	res, ok := api.ResourceByPlural(r.PathValue("plural"))
	if !ok {
		fail(w, http.StatusNotFound, "NotFound", "no such resource "+r.PathValue("plural"))
		return res, "", false
	}
	ns := r.PathValue("ns")
	// Only a list may span all namespaces of a namespaced kind.
	listAll := r.Method == http.MethodGet && r.PathValue("name") == ""
	if res.Namespaced && ns == "" && !listAll {
		fail(w, http.StatusNotFound, "NotFound", res.Plural+" live in a namespace: use /api/v1/namespaces/{ns}/"+res.Plural)
		return res, "", false
	}
	if !res.Namespaced && ns != "" {
		fail(w, http.StatusNotFound, "NotFound", res.Plural+" are not namespaced")
		return res, "", false
	}
	return res, ns, true
}

// maxBody bounds a request body.
const maxBody = 1 << 20

func decode(w http.ResponseWriter, r *http.Request, into any) bool {
	dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxBody))
	dec.DisallowUnknownFields()
	err := dec.Decode(into)
	if err == nil {
		// Exactly one JSON value: anything after it is an error too.
		if err = dec.Decode(&struct{}{}); err == io.EOF {
			return true
		} else if err == nil {
			err = errors.New("more than one JSON value")
		}
	}
	var tooBig *http.MaxBytesError
	if errors.As(err, &tooBig) {
		fail(w, http.StatusRequestEntityTooLarge, "RequestEntityTooLarge", fmt.Sprintf("request body is over %d bytes", maxBody))
		return false
	}
	fail(w, http.StatusBadRequest, "BadRequest", "request body: "+err.Error())
	return false
}

func reply(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	json.NewEncoder(w).Encode(v)
}

func fail(w http.ResponseWriter, code int, reason, message string) {
	reply(w, code, api.Status{Code: code, Reason: reason, Message: message})
}

// failStore maps store errors to status codes. Anything unexpected is a
// 500 with a generic message: database errors may quote data.
func failStore(w http.ResponseWriter, err error) {
	for _, m := range []struct {
		err    error
		code   int
		reason string
	}{
		{store.ErrNotFound, http.StatusNotFound, "NotFound"},
		{store.ErrExists, http.StatusConflict, "AlreadyExists"},
		{store.ErrConflict, http.StatusConflict, "Conflict"},
		{store.ErrGone, http.StatusGone, "Gone"},
		{store.ErrInvalid, http.StatusUnprocessableEntity, "Invalid"},
		{store.ErrForbidden, http.StatusForbidden, "Forbidden"},
		{store.ErrUnavailable, http.StatusServiceUnavailable, "ServiceUnavailable"},
	} {
		if errors.Is(err, m.err) {
			msg := err.Error()
			if m.code == http.StatusServiceUnavailable {
				log.Printf("store unavailable: %v", err)
				msg = "the store is unavailable; try again"
			}
			fail(w, m.code, m.reason, msg)
			return
		}
	}
	log.Printf("internal error: %v", err)
	fail(w, http.StatusInternalServerError, "InternalError", "internal error")
}

func (s *Server) list(w http.ResponseWriter, r *http.Request) {
	res, ns, ok := resource(w, r)
	if !ok {
		return
	}
	if _, ok := allow(w, r, verbList, res, ""); !ok {
		return
	}
	list, err := s.store.List(r.Context(), res, ns)
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, list)
}

func (s *Server) get(w http.ResponseWriter, r *http.Request) {
	res, ns, ok := resource(w, r)
	if !ok {
		return
	}
	if _, ok := allow(w, r, verbGet, res, r.PathValue("name")); !ok {
		return
	}
	if node, ok := identityOf(r.Context()).Node(); ok && res.Plural == "secrets" {
		if err := s.nodeMayReadSecret(r.Context(), node, ns, r.PathValue("name")); err != nil {
			failStore(w, err)
			return
		}
	}
	obj, err := s.store.Get(r.Context(), res, ns, r.PathValue("name"))
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, obj)
}

func (s *Server) create(w http.ResponseWriter, r *http.Request) {
	res, ns, ok := resource(w, r)
	if !ok {
		return
	}
	var obj api.Object
	if !decode(w, r, &obj) {
		return
	}
	if _, ok := allow(w, r, verbCreate, res, obj.Metadata.Name); !ok {
		return
	}
	out, err := s.store.Create(r.Context(), res, ns, &obj)
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusCreated, out)
}

func (s *Server) update(w http.ResponseWriter, r *http.Request)       { s.put(w, r, false) }
func (s *Server) updateStatus(w http.ResponseWriter, r *http.Request) { s.put(w, r, true) }

func (s *Server) put(w http.ResponseWriter, r *http.Request, status bool) {
	res, ns, ok := resource(w, r)
	if !ok {
		return
	}
	var obj api.Object
	if !decode(w, r, &obj) {
		return
	}
	name := r.PathValue("name")
	if obj.Metadata.Name != name {
		fail(w, http.StatusUnprocessableEntity, "Invalid", "metadata.name does not match the URL")
		return
	}
	if obj.Metadata.Namespace != "" && obj.Metadata.Namespace != ns {
		fail(w, http.StatusUnprocessableEntity, "Invalid", "metadata.namespace does not match the URL")
		return
	}
	verb := verbUpdate
	if status {
		verb = verbUpdateStatus
	}
	guard, ok := allow(w, r, verb, res, name)
	if !ok {
		return
	}
	out, err := s.store.UpdateIf(r.Context(), res, ns, &obj, status, guard)
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, out)
}

func (s *Server) delete(w http.ResponseWriter, r *http.Request) {
	res, ns, ok := resource(w, r)
	if !ok {
		return
	}
	if _, ok := allow(w, r, verbDelete, res, r.PathValue("name")); !ok {
		return
	}
	out, err := s.store.Delete(r.Context(), res, ns, r.PathValue("name"), r.URL.Query().Get("resourceVersion"))
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, out)
}

func (s *Server) bind(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Target string `json:"target"`
	}
	pods, _ := api.ResourceByPlural("pods")
	if _, ok := allow(w, r, verbBind, pods, r.PathValue("name")); !ok {
		return
	}
	if !decode(w, r, &body) {
		return
	}
	out, err := s.store.Bind(r.Context(), r.PathValue("ns"), r.PathValue("name"), body.Target)
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, out)
}

func (s *Server) watch(w http.ResponseWriter, r *http.Request) {
	res, ok := api.ResourceByPlural(r.PathValue("plural"))
	if !ok {
		fail(w, http.StatusNotFound, "NotFound", "no such resource "+r.PathValue("plural"))
		return
	}
	if _, ok := allow(w, r, verbWatch, res, ""); !ok {
		return
	}
	q := r.URL.Query()
	since, err := strconv.ParseInt(q.Get("resourceVersion"), 10, 64)
	if err != nil || since < 0 {
		fail(w, http.StatusBadRequest, "BadRequest", "resourceVersion must be a version from a list or an earlier watch")
		return
	}
	timeout := 30 * time.Second
	if t := q.Get("timeoutSeconds"); t != "" {
		secs, err := strconv.Atoi(t)
		if err != nil || secs < 0 {
			fail(w, http.StatusBadRequest, "BadRequest", "timeoutSeconds must be a whole number")
			return
		}
		timeout = time.Duration(secs) * time.Second
	}
	timeout = min(timeout, s.MaxWatch)
	result, err := s.store.Watch(r.Context(), res, q.Get("namespace"), since, timeout)
	if err != nil {
		failStore(w, err)
		return
	}
	reply(w, http.StatusOK, result)
}

// nodeMayReadSecret: a node reads a secret only while a pod bound to it,
// in the secret's namespace, has a volume from that secret (Kubernetes'
// Node authorizer has the same rule). A stolen node token then reaches
// the secrets of that node's pods, not every secret in the cluster.
// Whether the secret exists is not told either way: the answer is 403.
func (s *Server) nodeMayReadSecret(ctx context.Context, node, namespace, name string) error {
	pods, err := s.store.List(ctx, podsRes, namespace)
	if err != nil {
		return err
	}
	for _, p := range pods.Items {
		spec, err := api.Decode[api.PodSpec](p.Spec)
		if err != nil || spec.NodeName != node {
			continue
		}
		for _, v := range spec.Volumes {
			if v.Secret == name {
				return nil
			}
		}
	}
	return fmt.Errorf("%w: no pod on node %s uses secret %s/%s", store.ErrForbidden, node, namespace, name)
}

var podsRes, _ = api.ResourceByPlural("pods")
