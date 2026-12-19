package api

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestNamesAndKeys(t *testing.T) {
	for name, ok := range map[string]bool{
		"web": true, "web-1": true, "a.b.c": true, "0abc": true, strings.Repeat("a", 63): true,
		strings.Repeat("a.", 126) + "a": true, // 253 characters
		"":                              false, "Web": false, "-web": false, "web-": false, "a..b": false, "a/b": false, "a_b": false,
		strings.Repeat("a", 64): false, strings.Repeat("a.", 126) + "ab": false, "web\n": false,
	} {
		if got := ValidName(name) == nil; got != ok {
			t.Errorf("ValidName(%q) = %v, want %v", name, got, ok)
		}
	}
	for ns, ok := range map[string]bool{"default": true, "a-x": true, "": false, "a.b": false, "A": false, strings.Repeat("a", 64): false} {
		if got := ValidNamespace(ns) == nil; got != ok {
			t.Errorf("ValidNamespace(%q) = %v, want %v", ns, got, ok)
		}
	}
	// Keys of one namespace share a prefix no other namespace has.
	if k := Key("pods", "a", "x"); k != "pods/a/x" || strings.HasPrefix(Key("pods", "a-x", "y"), "pods/a/") {
		t.Errorf("keys: %q", k)
	}
	if Key("nodes", "", "n1") != "nodes//n1" {
		t.Error("cluster-scoped key")
	}
	for _, p := range []string{"nodes", "pods", "replicasets", "statefulsets", "services", "endpoints", "secrets", "jobs"} {
		r, ok := ResourceByPlural(p)
		if !ok || r.Namespaced != (p != "nodes") {
			t.Errorf("resource %s: %+v %v", p, r, ok)
		}
	}
	if _, ok := ResourceByPlural("namespaces"); ok {
		t.Error("unknown plural accepted")
	}
	if !SameJSON(json.RawMessage(`{"a": 1, "b":[1, 2]}`), json.RawMessage(`{"a":1,"b":[1,2]}`)) ||
		SameJSON(json.RawMessage(`{"a":1}`), json.RawMessage(`{"a":2}`)) ||
		!SameJSON(nil, json.RawMessage(`null`)) {
		t.Error("SameJSON")
	}
}
