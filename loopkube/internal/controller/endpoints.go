package controller

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sort"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

// endpoints keeps, for each service, an Endpoints object of the same name
// listing the pods the proxies may send to: selected by the service, bound,
// not finished, Ready, and with an IP. A pod that stops being Ready leaves
// the list in the next round; the proxies watch the list.
func (m *Manager) endpoints(ctx context.Context) error {
	byNS := map[string][]*api.Object{}
	for _, p := range sorted(m.pods.Items()) {
		byNS[p.Metadata.Namespace] = append(byNS[p.Metadata.Namespace], p)
	}
	current := m.eps.Items()
	var errs []error
	for _, svc := range sorted(m.svcs.Items()) {
		spec, err := api.Decode[api.ServiceSpec](svc.Spec)
		if err != nil {
			continue
		}
		want := api.EndpointsSpec{Addresses: []api.EndpointAddress{}}
		for _, p := range byNS[svc.Metadata.Namespace] {
			st := podStatus(p)
			node := podSpec(p).NodeName
			// ready means Running, so a finished pod never counts.
			if !spec.Matches(p.Metadata.Labels) || node == "" || !ready(p) || st.PodIP == "" {
				continue
			}
			want.Addresses = append(want.Addresses, api.EndpointAddress{IP: st.PodIP, Port: spec.Target(), Pod: p.Metadata.Name, Node: node})
		}
		sort.Slice(want.Addresses, func(i, j int) bool { return want.Addresses[i].Pod < want.Addresses[j].Pod })
		if err := m.writeEndpoints(ctx, svc, current[svc.Metadata.Namespace+"/"+svc.Metadata.Name], want); err != nil {
			errs = append(errs, fmt.Errorf("endpoints %s/%s: %w", svc.Metadata.Namespace, svc.Metadata.Name, err))
		}
	}
	return errors.Join(errs...)
}

func (m *Manager) writeEndpoints(ctx context.Context, svc, have *api.Object, want api.EndpointsSpec) error {
	owner := []api.OwnerReference{{Kind: svc.Kind, Name: svc.Metadata.Name, UID: svc.Metadata.UID, Controller: true}}
	next := api.Encode(want)
	var out *api.Object
	var err error
	switch {
	case have == nil:
		out, err = m.cfg.Client.Create(ctx, epRes, svc.Metadata.Namespace,
			&api.Object{Metadata: api.Meta{Name: svc.Metadata.Name, OwnerReferences: owner}, Spec: next})
	case api.SameJSON(have.Spec, next) && controllerOf(have) != nil && controllerOf(have).UID == svc.Metadata.UID:
		return nil
	default:
		// Also takes over endpoints left by an older service of the same
		// name (a new uid): they are rewritten, not deleted and made again.
		o := *have
		o.Spec = next
		o.Metadata.OwnerReferences = owner
		out, err = m.cfg.Client.Update(ctx, epRes, &o)
	}
	if code := client.Code(err); code == http.StatusConflict || code == http.StatusNotFound {
		return nil // changed meanwhile: the next round, with fresh copies
	}
	if err != nil {
		return err
	}
	m.eps.Put(out)
	return nil
}
