package apiserver

import (
	"crypto/sha256"
	"errors"
	"fmt"
	"strings"
	"testing"

	"loopkube/internal/api"
	"loopkube/internal/store"
)

// Identities other than admin, scheduler and node:<name> cannot come from the tokens
// file, but authorize must not rely on that: anything it does not know is
// refused.
func TestUnknownIdentitiesAreRefused(t *testing.T) {
	pods, _ := api.ResourceByPlural("pods")
	for _, id := range []Identity{"", "controllers", "Scheduler", "scheduler:x", "nodes:a", "Admin"} {
		for _, verb := range []string{verbGet, verbList, verbCreate, verbUpdateStatus, verbDelete} {
			if _, err := authorize(id, verb, pods, "p"); !errors.Is(err, store.ErrForbidden) {
				t.Errorf("%q %s: %v", id, verb, err)
			}
		}
	}
}

// The scheduler may read nodes and pods, bind, and write the status of
// unbound pods; nothing else.
func TestSchedulerRights(t *testing.T) {
	res := func(p string) api.Resource { r, _ := api.ResourceByPlural(p); return r }
	allowed := map[[2]string]bool{
		{"nodes", verbGet}: true, {"nodes", verbList}: true, {"nodes", verbWatch}: true,
		{"pods", verbGet}: true, {"pods", verbList}: true, {"pods", verbWatch}: true,
		{"pods", verbBind}: true, {"pods", verbUpdateStatus}: true,
	}
	for _, r := range api.Resources {
		for _, verb := range []string{verbGet, verbList, verbWatch, verbCreate, verbUpdate, verbUpdateStatus, verbDelete, verbBind} {
			_, err := authorize(Scheduler, verb, r, "x")
			if allowed[[2]string{r.Plural, verb}] != (err == nil) {
				t.Errorf("scheduler %s %s: %v", verb, r.Plural, err)
			}
		}
	}
	guard, _ := authorize(Scheduler, verbUpdateStatus, res("pods"), "p")
	unbound := &api.Object{Spec: api.Encode(api.PodSpec{Image: "i"})}
	bound := &api.Object{Spec: api.Encode(api.PodSpec{Image: "i", NodeName: "n"})}
	if guard == nil || guard(unbound) != nil || !errors.Is(guard(bound), store.ErrForbidden) {
		t.Fatal("the scheduler must write the status of unbound pods only")
	}
}

func TestControllerRights(t *testing.T) {
	allowed := map[[2]string]bool{}
	for _, p := range []string{"nodes", "replicasets", "statefulsets", "jobs", "pods"} {
		for _, v := range []string{verbGet, verbList, verbWatch} {
			allowed[[2]string{p, v}] = true
		}
	}
	for _, p := range []string{"nodes", "replicasets", "statefulsets", "jobs"} {
		allowed[[2]string{p, verbUpdateStatus}] = true
	}
	allowed[[2]string{"pods", verbCreate}] = true
	allowed[[2]string{"pods", verbDelete}] = true
	for _, v := range []string{verbGet, verbList, verbWatch} {
		allowed[[2]string{"services", v}] = true
	}
	for _, v := range []string{verbGet, verbList, verbWatch, verbCreate, verbUpdate, verbDelete} {
		allowed[[2]string{"endpoints", v}] = true
	}
	for _, r := range api.Resources {
		for _, verb := range []string{verbGet, verbList, verbWatch, verbCreate, verbUpdate, verbUpdateStatus, verbDelete, verbBind} {
			_, err := authorize(Controller, verb, r, "x")
			if allowed[[2]string{r.Plural, verb}] != (err == nil) {
				t.Errorf("controller %s %s: %v", verb, r.Plural, err)
			}
		}
	}
}

// Identify is exported (pki's tests use it): an empty token is no one,
// whatever the HTTP layer does with blank headers.
func TestIdentifyRefusesEmpty(t *testing.T) {
	tokens, err := LoadTokens(strings.NewReader(fmt.Sprintf("%x admin\n", sha256.Sum256([]byte("tok")))))
	if err != nil {
		t.Fatal(err)
	}
	if id, ok := tokens.Identify(""); ok || id != "" {
		t.Fatalf("empty token: %q %v", id, ok)
	}
	if id, ok := tokens.Identify("tok"); !ok || id != Admin {
		t.Fatalf("tok: %q %v", id, ok)
	}
}
