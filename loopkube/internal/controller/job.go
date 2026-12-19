package controller

import (
	"context"
	"errors"
	"fmt"

	"loopkube/internal/api"
)

// reconcileJobs keeps one unfinished pod per unfinished job, and finishes
// the job: Complete at the first Succeeded pod, Failed when Failed pods
// exceed backoffLimit. Finished pods are kept (their logs, and the count
// of failures, are the record); a pod that disappears without finishing
// (deleted, or evicted from a lost node) is simply replaced.
func (m *Manager) reconcileJobs(ctx context.Context) error {
	owned := m.owned()
	var errs []error
	for _, j := range sorted(m.jobs.Items()) {
		if err := m.job(ctx, j, owned[j.Metadata.UID]); err != nil {
			errs = append(errs, fmt.Errorf("job %s/%s: %w", j.Metadata.Namespace, j.Metadata.Name, err))
		}
	}
	return errors.Join(errs...)
}

func (m *Manager) job(ctx context.Context, j *api.Object, pods []*api.Object) error {
	spec, err := api.Decode[api.JobSpec](j.Spec)
	if err != nil {
		return err
	}
	old, _ := api.Decode[api.JobStatus](j.Status)
	st := api.JobStatus{Condition: old.Condition, ObservedGeneration: j.Metadata.Generation}
	for _, p := range pods {
		switch podStatus(p).Phase {
		case api.PodSucceeded:
			st.Succeeded++
		case api.PodFailed:
			st.Failed++
		default:
			st.Active++
		}
	}
	if st.Condition == "" {
		switch {
		case st.Succeeded > 0:
			st.Condition = api.JobComplete
		case st.Failed > spec.Limit():
			st.Condition = api.JobFailed
		case st.Active == 0:
			name := j.Metadata.Name + "-" + suffix()
			if err := m.createPod(ctx, j, name, spec.Template.Labels, spec.Template.Spec); err != nil {
				return err // a name clash too: the next round tries again
			}
			st.Active++
		}
	}
	if st.Condition != "" {
		// Finished: what still runs is a second copy (a pod replaced while
		// the first was only cut off), or the rest after a failure. Stop it.
		for _, p := range pods {
			if !terminal(podStatus(p)) {
				if err := m.deletePod(ctx, p, "job "+j.Metadata.Name+" is "+st.Condition); err != nil {
					return err
				}
				st.Active--
			}
		}
	}
	if st.Condition != "" && old.Condition == "" {
		m.cfg.Log.Printf("job %s/%s: %s (%d succeeded, %d failed)", j.Metadata.Namespace, j.Metadata.Name,
			st.Condition, st.Succeeded, st.Failed)
	}
	return m.updateStatus(ctx, m.jobs, jobRes, j, st)
}
