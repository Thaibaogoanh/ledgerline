// Package api defines loopkube's objects: the parts every object shares
// (metadata, spec, status) and the resources the API server serves.
//
// Objects are kept generic: the API server stores and versions them
// without understanding their spec. Controllers (B2 onward) decode the
// spec of the kinds they own.
package api

import (
	"bytes"
	"encoding/json"
	"fmt"
	"regexp"
	"strings"
)

type OwnerReference struct {
	Kind       string `json:"kind"`
	Name       string `json:"name"`
	UID        string `json:"uid"`
	Controller bool   `json:"controller,omitempty"`
}

type Meta struct {
	Name              string            `json:"name"`
	Namespace         string            `json:"namespace,omitempty"`
	UID               string            `json:"uid,omitempty"`
	ResourceVersion   string            `json:"resourceVersion,omitempty"`
	Generation        int64             `json:"generation,omitempty"`
	CreationTimestamp string            `json:"creationTimestamp,omitempty"`
	Labels            map[string]string `json:"labels,omitempty"`
	Annotations       map[string]string `json:"annotations,omitempty"`
	OwnerReferences   []OwnerReference  `json:"ownerReferences,omitempty"`
}

// Object is any loopkube object. Spec and Status stay raw JSON here.
type Object struct {
	APIVersion string          `json:"apiVersion"`
	Kind       string          `json:"kind"`
	Metadata   Meta            `json:"metadata"`
	Spec       json.RawMessage `json:"spec,omitempty"`
	Status     json.RawMessage `json:"status,omitempty"`
	// Data holds a Secret's values. Never logged.
	Data map[string]string `json:"data,omitempty"`
}

const APIVersion = "loopkube/v1"

// Resource is one REST collection, e.g. "pods".
type Resource struct {
	Plural     string
	Kind       string
	Namespaced bool
}

var Resources = []Resource{
	{"nodes", "Node", false},
	{"pods", "Pod", true},
	{"replicasets", "ReplicaSet", true},
	{"statefulsets", "StatefulSet", true},
	{"services", "Service", true},
	{"endpoints", "Endpoints", true},
	{"secrets", "Secret", true},
	{"jobs", "Job", true},
}

func ResourceByPlural(plural string) (Resource, bool) {
	for _, r := range Resources {
		if r.Plural == plural {
			return r, true
		}
	}
	return Resource{}, false
}

// A DNS-1123 label (namespaces, and the parts of names).
var label = regexp.MustCompile(`^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`)

// ValidName: a DNS-1123 subdomain, at most 253 characters.
func ValidName(name string) error {
	if name == "" || len(name) > 253 {
		return fmt.Errorf("name %q must be 1 to 253 characters", name)
	}
	for _, part := range strings.Split(name, ".") {
		if len(part) > 63 || !label.MatchString(part) {
			return fmt.Errorf("name %q must be lowercase letters, digits, '-' and '.'", name)
		}
	}
	return nil
}

func ValidNamespace(ns string) error {
	if len(ns) > 63 || !label.MatchString(ns) {
		return fmt.Errorf("namespace %q must be a lowercase DNS label", ns)
	}
	return nil
}

// Key is how an object is stored: "<plural>/<namespace>/<name>" (an empty
// namespace for cluster-scoped kinds). '/' cannot appear in names, so keys
// of one collection (or one namespace) share a prefix and sort together.
func Key(plural, namespace, name string) string {
	return plural + "/" + namespace + "/" + name
}

// SameJSON compares two JSON documents ignoring whitespace.
func SameJSON(a, b json.RawMessage) bool {
	var ca, cb bytes.Buffer
	if len(a) == 0 {
		a = json.RawMessage("null")
	}
	if len(b) == 0 {
		b = json.RawMessage("null")
	}
	if json.Compact(&ca, a) != nil || json.Compact(&cb, b) != nil {
		return false
	}
	return bytes.Equal(ca.Bytes(), cb.Bytes())
}

// Event is one change, as a watch delivers it.
type Event struct {
	Type   string  `json:"type"` // ADDED, MODIFIED, DELETED
	Object *Object `json:"object"`
}

// WatchResult is one long-poll answer: the events after the requested
// resourceVersion, and the version to ask from next time.
type WatchResult struct {
	ResourceVersion string  `json:"resourceVersion"`
	Events          []Event `json:"events"`
}

// List is a collection read in one snapshot: watching from its
// ResourceVersion misses nothing and repeats nothing.
type List struct {
	ResourceVersion string    `json:"resourceVersion"`
	Items           []*Object `json:"items"`
}

// Status is the body of every error answer.
type Status struct {
	Code    int    `json:"code"`
	Reason  string `json:"reason"` // NotFound, AlreadyExists, Conflict, Gone, ...
	Message string `json:"message"`
}
