// Package client talks to the loopkube API server: the agent, the
// scheduler and the controllers all go through it, never to loopdb.
package client

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"time"

	"loopkube/internal/api"
)

type Client struct {
	Base  string // http://127.0.0.1:6443
	Token string // bearer token; never logged
	HTTP  *http.Client
}

func New(base, token string) *Client {
	return &Client{Base: base, Token: token, HTTP: &http.Client{Timeout: 90 * time.Second}}
}

// Error is an answer with an error status.
type Error struct {
	api.Status
}

func (e *Error) Error() string {
	return fmt.Sprintf("%d %s: %s", e.Code, e.Reason, e.Message)
}

// Code returns the HTTP status of an API error, or 0 for anything else
// (no answer at all, for example).
func Code(err error) int {
	var e *Error
	if errors.As(err, &e) {
		return e.Code
	}
	return 0
}

func path(res api.Resource, namespace, name string) string {
	p := "/api/v1/"
	if res.Namespaced && namespace != "" {
		p += "namespaces/" + url.PathEscape(namespace) + "/"
	}
	p += res.Plural
	if name != "" {
		p += "/" + url.PathEscape(name)
	}
	return p
}

func (c *Client) do(ctx context.Context, method, p string, body, into any) error {
	var r io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			return err
		}
		r = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.Base+p, r)
	if err != nil {
		return err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if c.Token != "" {
		req.Header.Set("Authorization", "Bearer "+c.Token)
	}
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	b, err := io.ReadAll(io.LimitReader(resp.Body, 64<<20))
	if err != nil {
		return err
	}
	if resp.StatusCode >= 300 {
		e := &Error{}
		if json.Unmarshal(b, &e.Status) != nil || e.Code == 0 {
			e.Status = api.Status{Code: resp.StatusCode, Reason: http.StatusText(resp.StatusCode), Message: string(b)}
		}
		return e
	}
	if into != nil {
		return json.Unmarshal(b, into)
	}
	return nil
}

func (c *Client) Get(ctx context.Context, res api.Resource, namespace, name string) (*api.Object, error) {
	var o api.Object
	return &o, c.do(ctx, "GET", path(res, namespace, name), nil, &o)
}

// List reads one namespace, or all with namespace "".
func (c *Client) List(ctx context.Context, res api.Resource, namespace string) (*api.List, error) {
	var l api.List
	return &l, c.do(ctx, "GET", path(res, namespace, ""), nil, &l)
}

func (c *Client) Create(ctx context.Context, res api.Resource, namespace string, obj *api.Object) (*api.Object, error) {
	var o api.Object
	return &o, c.do(ctx, "POST", path(res, namespace, ""), obj, &o)
}

func (c *Client) Update(ctx context.Context, res api.Resource, obj *api.Object) (*api.Object, error) {
	var o api.Object
	return &o, c.do(ctx, "PUT", path(res, obj.Metadata.Namespace, obj.Metadata.Name), obj, &o)
}

func (c *Client) UpdateStatus(ctx context.Context, res api.Resource, obj *api.Object) (*api.Object, error) {
	var o api.Object
	return &o, c.do(ctx, "PUT", path(res, obj.Metadata.Namespace, obj.Metadata.Name)+"/status", obj, &o)
}

// Delete with resourceVersion "" deletes whatever version is stored.
func (c *Client) Delete(ctx context.Context, res api.Resource, namespace, name, resourceVersion string) error {
	p := path(res, namespace, name)
	if resourceVersion != "" {
		p += "?resourceVersion=" + url.QueryEscape(resourceVersion)
	}
	return c.do(ctx, "DELETE", p, nil, nil)
}

func (c *Client) Bind(ctx context.Context, namespace, name, node string) (*api.Object, error) {
	var o api.Object
	pods, _ := api.ResourceByPlural("pods")
	return &o, c.do(ctx, "POST", path(pods, namespace, name)+"/binding", map[string]string{"target": node}, &o)
}

// Watch long-polls for changes after resourceVersion. A 410 (Code(err) ==
// 410) means: list again.
func (c *Client) Watch(ctx context.Context, res api.Resource, namespace, resourceVersion string, timeout time.Duration) (*api.WatchResult, error) {
	q := url.Values{"resourceVersion": {resourceVersion}, "timeoutSeconds": {strconv.Itoa(int(timeout / time.Second))}}
	if namespace != "" {
		q.Set("namespace", namespace)
	}
	var w api.WatchResult
	return &w, c.do(ctx, "GET", "/api/v1/watch/"+res.Plural+"?"+q.Encode(), nil, &w)
}

// Informer keeps a local copy of one collection, current through list
// then watch, and relists on 410. Controllers read the copy and act; they
// never trust it for writes (those carry resourceVersion and may get 409).
type Informer struct {
	c         *Client
	res       api.Resource
	namespace string
	version   string
	items     map[string]*api.Object // namespace/name
}

func NewInformer(c *Client, res api.Resource, namespace string) *Informer {
	return &Informer{c: c, res: res, namespace: namespace}
}

func key(o *api.Object) string { return o.Metadata.Namespace + "/" + o.Metadata.Name }

// Sync brings the copy up to date, waiting up to wait for a change. It
// returns whether anything changed.
func (in *Informer) Sync(ctx context.Context, wait time.Duration) (bool, error) {
	if in.items == nil {
		l, err := in.c.List(ctx, in.res, in.namespace)
		if err != nil {
			return false, err
		}
		in.items = map[string]*api.Object{}
		for _, o := range l.Items {
			in.items[key(o)] = o
		}
		in.version = l.ResourceVersion
		return true, nil
	}
	w, err := in.c.Watch(ctx, in.res, in.namespace, in.version, wait)
	if Code(err) == http.StatusGone {
		in.items = nil // fell behind compaction: list again
		return in.Sync(ctx, wait)
	}
	if err != nil {
		return false, err
	}
	for _, e := range w.Events {
		if e.Type == "DELETED" {
			delete(in.items, key(e.Object))
		} else {
			in.Put(e.Object) // an event older than our own write keeps the write
		}
	}
	in.version = w.ResourceVersion
	return len(w.Events) > 0, nil
}

// Items returns the current copy (shared: do not modify the objects).
func (in *Informer) Items() map[string]*api.Object { return in.items }

// Put records a write this process made, so the next reconcile sees it
// before the watch delivers it. Older versions never replace newer ones.
func (in *Informer) Put(o *api.Object) {
	if in.items == nil {
		return
	}
	if old, ok := in.items[key(o)]; ok {
		a, _ := strconv.ParseInt(old.Metadata.ResourceVersion, 10, 64)
		b, _ := strconv.ParseInt(o.Metadata.ResourceVersion, 10, 64)
		if b < a {
			return
		}
	}
	in.items[key(o)] = o
}

// Drop records a delete this process made, like Put does for writes.
func (in *Informer) Drop(o *api.Object) {
	if in.items != nil {
		delete(in.items, key(o))
	}
}
