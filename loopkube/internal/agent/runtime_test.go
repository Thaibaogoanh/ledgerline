package agent

import (
	"context"
	"strings"
	"testing"

	"loopkube/internal/api"
)

// The agent is root: it must never act on a container that is not
// loopkube's, whatever a pod's uid or a listing contains.
func TestOnlyLoopkubeContainersAreTouched(t *testing.T) {
	for id, ok := range map[string]bool{
		ContainerID("8145f5d1-c6c3-4522-9f5d-2652e17b5266"): true,
		"box-1": false, "lk-": false, "lk-../../etc": false, "lk-ABC": false, "lk-a b": false,
		"lk-" + strings.Repeat("a", 61): false, "LK-abc": false, "xlk-abc": false,
	} {
		if got := ownID(id) == nil; got != ok {
			t.Errorf("ownID(%q) = %v, want %v", id, got, ok)
		}
	}
	// Refused before loopbox is even run (the binary does not exist).
	lb := &Loopbox{Binary: "/nonexistent/loopbox"}
	for _, err := range []error{
		lb.Start(context.Background(), "box-1", &api.PodSpec{Image: "x"}, StartOptions{}),
		lb.Remove(context.Background(), "box-1"),
	} {
		if err == nil || !strings.Contains(err.Error(), "not a loopkube container") {
			t.Errorf("foreign container: %v", err)
		}
	}
}

func TestBackoffSchedule(t *testing.T) {
	a := New(Config{BackoffBase: 10e9, BackoffMax: 300e9})
	want := []int{10, 20, 40, 80, 160, 300, 300}
	for i, w := range want {
		if got := int(a.backoff(i + 1).Seconds()); got != w {
			t.Errorf("crash %d: %d s, want %d s", i+1, got, w)
		}
	}
}

func TestCreateArgs(t *testing.T) {
	lb := &Loopbox{Net: "none"}
	spec := &api.PodSpec{Image: "busybox", Command: []string{"sleep", "1"},
		Resources: api.Amounts{MilliCPU: 250, MemoryBytes: 1 << 20, Pids: 8}, Env: map[string]string{"B": "2", "A": "1"}}
	got := strings.Join(lb.createArgs("lk-x", spec, StartOptions{Hostname: "web-1", Mounts: []Mount{
		{Host: "/v/default/data", Path: "/data"},
		{Host: "/v/default/conf", Path: "/etc/app", ReadOnly: true},
	}}), " ")
	want := "create --name lk-x --image busybox --net none --hostname web-1 --memory 1048576 --cpus 0.250 --pids 8 --env A=1 --env B=2 " +
		"--volume /v/default/data:/data --volume /v/default/conf:/etc/app:ro -- sleep 1"
	if got != want {
		t.Fatalf("\n got %s\nwant %s", got, want)
	}
}

func TestPodHostname(t *testing.T) {
	long := strings.Repeat("a", 62) + "-b.c"
	for name, want := range map[string]string{"web-1": "web-1", "db.primary": "db.primary", long: strings.Repeat("a", 62)} {
		if got := PodHostname(name); got != want {
			t.Errorf("PodHostname(%q) = %q, want %q", name, got, want)
		}
	}
}
