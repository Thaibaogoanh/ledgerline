package controller

import (
	"testing"
	"time"

	"loopkube/internal/api"
	"loopkube/internal/client"
)

func jobSpec(policy string, limit *int) api.JobSpec {
	return api.JobSpec{BackoffLimit: limit,
		Template: api.PodTemplate{Labels: map[string]string{"app": "once"}, Spec: api.PodSpec{Image: "i", RestartPolicy: policy}}}
}

func (c *cluster) jobStatus(name string) api.JobStatus {
	c.t.Helper()
	o, err := c.admin.Get(ctx, jobRes, "default", name)
	if err != nil {
		c.t.Fatal(err)
	}
	st, _ := api.Decode[api.JobStatus](o.Status)
	return st
}

// unfinished: the job's pods that are neither Succeeded nor Failed.
func (c *cluster) unfinished(job *api.Object) []*api.Object {
	var out []*api.Object
	for _, p := range c.podsOf(job) {
		if !terminal(podStatus(p)) {
			out = append(out, p)
		}
	}
	return out
}

func TestJobReplacesALostPodThenCompletesOnce(t *testing.T) {
	c := newCluster(t)
	j := c.create(jobRes, "once", jobSpec("OnFailure", nil))
	c.start(nil)
	eventually(t, 10*time.Second, "a pod", func() bool { return len(c.podsOf(j)) == 1 })
	first := c.podsOf(j)[0]
	if first.Metadata.Labels["app"] != "once" || podSpec(first).RestartPolicy != "OnFailure" {
		t.Fatalf("pod not from the template: %+v %s", first.Metadata, first.Spec)
	}

	// Deleted before it finished (an eviction does exactly this): replaced.
	if err := c.admin.Delete(ctx, podsRes, "default", first.Metadata.Name, ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "replacement", func() bool {
		ps := c.podsOf(j)
		return len(ps) == 1 && ps[0].Metadata.Name != first.Metadata.Name
	})
	second := c.podsOf(j)[0].Metadata.Name
	eventually(t, 10*time.Second, "status active", func() bool { return c.jobStatus("once").Active == 1 })

	c.setPod(second, api.PodStatus{Phase: api.PodSucceeded})
	eventually(t, 10*time.Second, "complete", func() bool {
		st := c.jobStatus("once")
		return st.Condition == api.JobComplete && st.Succeeded == 1 && st.Active == 0
	})

	// Finished for good: its pod deleted, nothing new starts.
	if err := c.admin.Delete(ctx, podsRes, "default", second, ""); err != nil {
		t.Fatal(err)
	}
	time.Sleep(500 * time.Millisecond)
	if ps := c.podsOf(j); len(ps) != 0 {
		t.Fatalf("a complete job started %v", names(ps))
	}
	if st := c.jobStatus("once"); st.Condition != api.JobComplete {
		t.Fatalf("condition changed: %+v", st)
	}
}

func TestJobFailsPastItsBackoffLimit(t *testing.T) {
	c := newCluster(t)
	one := 1
	j := c.create(jobRes, "flaky", jobSpec("Never", &one))
	c.start(nil)
	failNext := func(n int) string {
		var name string
		eventually(t, 10*time.Second, "pod to fail", func() bool {
			u := c.unfinished(j)
			if len(u) == 1 && len(c.podsOf(j)) == n {
				name = u[0].Metadata.Name
				return true
			}
			return false
		})
		c.setPod(name, api.PodStatus{Phase: api.PodFailed})
		return name
	}
	failNext(1)
	// One failure is within the limit: a second pod.
	failNext(2)
	eventually(t, 10*time.Second, "failed", func() bool {
		st := c.jobStatus("flaky")
		return st.Condition == api.JobFailed && st.Failed == 2 && st.Active == 0
	})
	time.Sleep(500 * time.Millisecond)
	if ps := c.podsOf(j); len(ps) != 2 {
		t.Fatalf("a failed job kept starting pods: %v", names(ps))
	}
}

func TestBackoffLimitZeroFailsAtTheFirstFailure(t *testing.T) {
	c := newCluster(t)
	zero := 0
	j := c.create(jobRes, "strict", jobSpec("Never", &zero))
	c.start(nil)
	eventually(t, 10*time.Second, "a pod", func() bool { return len(c.podsOf(j)) == 1 })
	c.setPod(c.podsOf(j)[0].Metadata.Name, api.PodStatus{Phase: api.PodFailed})
	eventually(t, 10*time.Second, "failed", func() bool { return c.jobStatus("strict").Condition == api.JobFailed })
	if s := jobSpec("Never", nil); s.Limit() != api.DefaultBackoffLimit {
		t.Fatalf("default limit %d", s.Limit())
	}
}

// Two pods of one job can run at once (the first was only cut off from
// the API); when one succeeds the other is stopped.
func TestACompleteJobStopsItsOtherPods(t *testing.T) {
	c := newCluster(t)
	j := c.create(jobRes, "twice", jobSpec("OnFailure", nil))
	extra := &api.Object{Metadata: api.Meta{Name: "twice-extra", OwnerReferences: []api.OwnerReference{
		{Kind: "Job", Name: "twice", UID: j.Metadata.UID, Controller: true}}},
		Spec: api.Encode(api.PodSpec{Image: "i", RestartPolicy: "OnFailure"})}
	if _, err := c.admin.Create(ctx, podsRes, "default", extra); err != nil {
		t.Fatal(err)
	}
	c.start(nil)
	time.Sleep(300 * time.Millisecond)
	if ps := c.podsOf(j); len(ps) != 1 {
		t.Fatalf("an active pod exists, yet the job made another: %v", names(ps))
	}
	c.setPod("twice-extra", api.PodStatus{Phase: api.PodSucceeded})
	eventually(t, 10*time.Second, "complete", func() bool { return c.jobStatus("twice").Condition == api.JobComplete })

	// Now with a second, unfinished copy beside the one that succeeds.
	j2 := c.create(jobRes, "pair", jobSpec("OnFailure", nil))
	eventually(t, 10*time.Second, "a pod", func() bool { return len(c.podsOf(j2)) == 1 })
	second := &api.Object{Metadata: api.Meta{Name: "pair-second", OwnerReferences: []api.OwnerReference{
		{Kind: "Job", Name: "pair", UID: j2.Metadata.UID, Controller: true}}},
		Spec: api.Encode(api.PodSpec{Image: "i", RestartPolicy: "OnFailure"})}
	if _, err := c.admin.Create(ctx, podsRes, "default", second); err != nil {
		t.Fatal(err)
	}
	c.setPod("pair-second", api.PodStatus{Phase: api.PodSucceeded})
	eventually(t, 10*time.Second, "the other copy stopped", func() bool {
		st := c.jobStatus("pair")
		return st.Condition == api.JobComplete && len(c.unfinished(j2)) == 0 && len(c.podsOf(j2)) == 1
	})
}

// The C2 chaos finding: a one-shot pod on a lost node was evicted and
// nothing replaced it. A job's pod is replaced.
func TestAJobPodEvictedFromALostNodeIsReplaced(t *testing.T) {
	c := newCluster(t)
	c.node("lost", time.Now())
	j := c.create(jobRes, "publish", jobSpec("OnFailure", nil))
	c.start(func(cfg *Config) { cfg.LeaseGrace = time.Second; cfg.EvictAfter = time.Second })
	eventually(t, 10*time.Second, "a pod", func() bool { return len(c.podsOf(j)) == 1 })
	first := c.podsOf(j)[0].Metadata.Name
	c.bind(first, "lost")
	eventually(t, 15*time.Second, "evicted and replaced", func() bool {
		_, err := c.admin.Get(ctx, podsRes, "default", first)
		ps := c.podsOf(j)
		return client.Code(err) == 404 && len(ps) == 1 && ps[0].Metadata.Name != first
	})
}

func TestDeletingAJobDeletesItsPods(t *testing.T) {
	c := newCluster(t)
	j := c.create(jobRes, "gone", jobSpec("Never", nil))
	c.start(nil)
	eventually(t, 10*time.Second, "a pod", func() bool { return len(c.podsOf(j)) == 1 })
	if err := c.admin.Delete(ctx, jobRes, "default", "gone", ""); err != nil {
		t.Fatal(err)
	}
	eventually(t, 10*time.Second, "pods collected", func() bool { return len(c.podsOf(j)) == 0 })
}
