package apiserver

import (
	"errors"
	"testing"

	"loopkube/internal/api"
	"loopkube/internal/store"
)

// Identities other than admin and node:<name> cannot come from the tokens
// file, but authorize must not rely on that: anything it does not know is
// refused.
func TestUnknownIdentitiesAreRefused(t *testing.T) {
	pods, _ := api.ResourceByPlural("pods")
	for _, id := range []Identity{"", "scheduler", "nodes:a", "Admin"} {
		for _, verb := range []string{verbGet, verbList, verbCreate, verbUpdateStatus, verbDelete} {
			if _, err := authorize(id, verb, pods, "p"); !errors.Is(err, store.ErrForbidden) {
				t.Errorf("%q %s: %v", id, verb, err)
			}
		}
	}
}
