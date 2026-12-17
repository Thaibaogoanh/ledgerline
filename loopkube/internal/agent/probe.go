package agent

import (
	"context"
	"errors"
	"net"
	"strconv"
	"time"

	"loopkube/internal/api"
)

type probeState struct {
	ok    bool // readiness: currently ready
	fails int  // consecutive failures
	last  time.Time
}

func secs(n, def int) int {
	if n <= 0 {
		return def
	}
	return n
}

// due: past the initial delay, and a period since the last run.
func (a *Agent) due(p *api.Probe, ps *probeState, started, now time.Time) bool {
	if now.Before(started.Add(time.Duration(p.InitialDelaySeconds) * a.cfg.ProbeUnit)) {
		return false
	}
	return ps.last.IsZero() || !now.Before(ps.last.Add(time.Duration(secs(p.PeriodSeconds, 10))*a.cfg.ProbeUnit))
}

// check runs one probe.
func (a *Agent) check(ctx context.Context, id string, c *Container, p *api.Probe) bool {
	timeout := time.Duration(secs(p.TimeoutSeconds, 1)) * a.cfg.ProbeUnit
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	if p.TCPPort != 0 {
		if c.IP == "" {
			return false
		}
		var d net.Dialer
		conn, err := d.DialContext(ctx, "tcp", net.JoinHostPort(c.IP, strconv.Itoa(p.TCPPort)))
		if err != nil {
			return false
		}
		conn.Close()
		return true
	}
	code, err := a.cfg.Runtime.Exec(ctx, id, p.Exec)
	if errors.Is(err, ErrNoExec) {
		a.cfg.Log.Printf("exec probe on %s: %v", id, err)
	}
	return err == nil && code == 0
}

// probe runs the probes that are due and reports whether liveness has
// failed often enough that the container must be killed. Readiness only
// decides whether the pod is Ready (B5 sends traffic to Ready pods only).
func (a *Agent) probe(ctx context.Context, id string, c *Container, spec *api.PodSpec, st *podState, now time.Time) bool {
	if p := spec.ReadinessProbe; p != nil && a.due(p, &st.ready, st.containerStarted, now) {
		st.ready.last = now
		if a.check(ctx, id, c, p) {
			st.ready.ok, st.ready.fails = true, 0
		} else if st.ready.fails++; st.ready.fails >= secs(p.FailureThreshold, 3) {
			st.ready.ok = false
		}
	}
	if p := spec.LivenessProbe; p != nil && a.due(p, &st.live, st.containerStarted, now) {
		st.live.last = now
		if a.check(ctx, id, c, p) {
			st.live.fails = 0
		} else if st.live.fails++; st.live.fails >= secs(p.FailureThreshold, 3) {
			a.cfg.Log.Printf("liveness probe of %s failed %d times: killing it", id, st.live.fails)
			return true
		}
	}
	return false
}
