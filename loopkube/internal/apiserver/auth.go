package apiserver

import (
	"bufio"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"strings"

	"loopkube/internal/api"
	"loopkube/internal/store"
)

// Identity is who a request comes from: "admin", "scheduler",
// "controller" or "node:<name>".
type Identity string

const (
	Admin      Identity = "admin"
	Scheduler  Identity = "scheduler"
	Controller Identity = "controller"
)

// Node returns the node's name for a node identity.
func (id Identity) Node() (string, bool) {
	return strings.CutPrefix(string(id), "node:")
}

// Tokens maps bearer tokens to identities. Only SHA-256 hashes of the
// tokens are kept, in memory and in the file, so reading the file does not
// give anyone a token.
type Tokens struct {
	byHash map[[32]byte]Identity
}

// LoadTokens reads lines "<sha256 hex of the token> <identity>"; blank
// lines and lines starting with # are skipped.
//
//	printf %s "$TOKEN" | sha256sum   # gives the hash for the file
func LoadTokens(r io.Reader) (*Tokens, error) {
	t := &Tokens{byHash: map[[32]byte]Identity{}}
	sc := bufio.NewScanner(r)
	for n := 1; sc.Scan(); n++ {
		line := strings.TrimSpace(sc.Text())
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		fields := strings.Fields(line)
		if len(fields) != 2 {
			return nil, fmt.Errorf("tokens line %d: want \"<sha256 hex> <identity>\"", n)
		}
		raw, err := hex.DecodeString(fields[0])
		if err != nil || len(raw) != 32 {
			return nil, fmt.Errorf("tokens line %d: the first field must be 64 hex digits (a SHA-256, never the token itself)", n)
		}
		id := Identity(fields[1])
		if node, ok := id.Node(); ok {
			if err := api.ValidName(node); err != nil {
				return nil, fmt.Errorf("tokens line %d: %v", n, err)
			}
		} else if id != Admin && id != Scheduler && id != Controller {
			return nil, fmt.Errorf("tokens line %d: identity must be admin, scheduler, controller or node:<name>, not %q", n, id)
		}
		var h [32]byte
		copy(h[:], raw)
		if _, dup := t.byHash[h]; dup {
			return nil, fmt.Errorf("tokens line %d: the same token twice", n)
		}
		t.byHash[h] = id
	}
	if err := sc.Err(); err != nil {
		return nil, err
	}
	if len(t.byHash) == 0 {
		return nil, fmt.Errorf("the tokens file has no tokens")
	}
	return t, nil
}

// authenticate finds the identity of a bearer token. The lookup is by
// hash, so timing reveals at most something about the hash of what the
// caller sent, nothing about stored tokens.
func (t *Tokens) authenticate(r *http.Request) (Identity, bool) {
	token, ok := strings.CutPrefix(r.Header.Get("Authorization"), "Bearer ")
	if !ok {
		return "", false
	}
	return t.Identify(token)
}

// Identify maps a token to its identity. The map is keyed by the hash, so
// the lookup never compares the token itself byte by byte.
func (t *Tokens) Identify(token string) (Identity, bool) {
	if token == "" {
		return "", false
	}
	id, ok := t.byHash[sha256.Sum256([]byte(token))]
	return id, ok
}

type identityKey struct{}

func identityOf(ctx context.Context) Identity {
	id, _ := ctx.Value(identityKey{}).(Identity)
	return id
}

// Verbs a request can be.
const (
	verbGet          = "get"
	verbList         = "list"
	verbWatch        = "watch"
	verbCreate       = "create"
	verbUpdate       = "update"
	verbUpdateStatus = "update-status"
	verbDelete       = "delete"
	verbBind         = "bind"
)

// authorize says whether id may do verb on the object, and returns a guard
// for checks that need the stored object. The node rules follow the
// Kubernetes NodeRestriction admission plugin: a node agent can read
// nodes and pods, register and renew only its own Node, and write the
// status only of pods bound to it. The binding is checked on the stored
// pod, inside the write transaction: what the request body says about
// spec.nodeName does not count.
//
// The scheduler reads nodes and pods, binds pods, and writes the status
// only of pods that are not bound yet (to say why they stay Pending): once
// a pod is bound, its status belongs to that node's agent.
func authorize(id Identity, verb string, res api.Resource, name string) (store.Guard, error) {
	if id == Admin {
		return nil, nil
	}
	read := verb == verbGet || verb == verbList || verb == verbWatch
	if id == Controller {
		return nil, controllerRights(verb, res, name, read)
	}
	if id == Scheduler {
		switch {
		case (res.Plural == "nodes" || res.Plural == "pods") && read:
			return nil, nil
		case res.Plural == "pods" && verb == verbBind:
			return nil, nil
		case res.Plural == "pods" && verb == verbUpdateStatus:
			return func(stored *api.Object) error {
				spec, err := api.Decode[api.PodSpec](stored.Spec)
				if err != nil || spec.NodeName != "" {
					return fmt.Errorf("%w: pod %s/%s is bound; its status belongs to its node", store.ErrForbidden, stored.Metadata.Namespace, stored.Metadata.Name)
				}
				return nil
			}, nil
		}
		return nil, forbidden(id, verb, res, name)
	}
	node, ok := id.Node()
	if !ok {
		return nil, forbidden(id, verb, res, name)
	}
	switch res.Plural {
	case "nodes":
		if read {
			return nil, nil
		}
		if (verb == verbCreate || verb == verbUpdate || verb == verbUpdateStatus) && name == node {
			return nil, nil
		}
	case "services", "endpoints":
		// The node's proxy and the pods' /etc/hosts.
		if read {
			return nil, nil
		}
	case "secrets":
		// One secret by name, and only one a pod bound to this node
		// uses: the get handler checks that against the stored pods
		// (nodeMayReadSecret). Never a list or a watch.
		if verb == verbGet {
			return nil, nil
		}
	case "pods":
		if read {
			return nil, nil
		}
		if verb == verbUpdateStatus {
			return func(stored *api.Object) error {
				spec, err := api.Decode[api.PodSpec](stored.Spec)
				if err != nil || spec.NodeName != node {
					return fmt.Errorf("%w: pod %s/%s is not bound to node %s", store.ErrForbidden, stored.Metadata.Namespace, stored.Metadata.Name, node)
				}
				return nil
			}, nil
		}
	}
	return nil, forbidden(id, verb, res, name)
}

// controllerRights: the controllers read what they reconcile, create and
// delete pods (ReplicaSet, StatefulSet, eviction of a lost node's pods),
// write the status of what they own: replica sets, stateful sets, jobs, and
// nodes (NotReady when the lease expires), and write endpoints whole. Never secrets, never binding,
// never a spec they do not own.
func controllerRights(verb string, res api.Resource, name string, read bool) error {
	switch res.Plural {
	case "nodes", "replicasets", "statefulsets", "jobs":
		if read || verb == verbUpdateStatus {
			return nil
		}
	case "pods":
		if read || verb == verbCreate || verb == verbDelete {
			return nil
		}
	case "services":
		if read {
			return nil
		}
	case "endpoints":
		// The endpoints controller owns them whole.
		if read || verb == verbCreate || verb == verbUpdate || verb == verbDelete {
			return nil
		}
	}
	return forbidden(Controller, verb, res, name)
}

func forbidden(id Identity, verb string, res api.Resource, name string) error {
	target := res.Plural
	if name != "" {
		target += " " + name
	}
	return fmt.Errorf("%w: %s may not %s %s", store.ErrForbidden, id, verb, target)
}
