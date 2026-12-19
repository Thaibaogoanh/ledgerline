package main

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// Child is loopdb-server started by loopdb-tls itself, for running both
// in one container:
//
//	loopdb-tls --listen 0.0.0.0:5432 --backend 127.0.0.1:5433 --cert c --key k -- \
//	    loopdb-server --data /data/ledger.db --auth-file /secrets/auth --listen 127.0.0.1:5433
//
// The plain-text hop from the proxy to loopdb then never leaves the
// container's own loopback: no other pod, and nothing on the node, can
// reach loopdb without TLS. (A Kubernetes pod would run the two as
// containers sharing one network namespace; loopkube pods have one
// container.)
//
// The two live and die together: when loopdb exits, loopdb-tls exits with
// its status, so the orchestrator sees the container fail and restarts it;
// when loopdb-tls is told to stop, it stops loopdb first; when loopdb-tls
// is killed outright, the kernel kills loopdb too (Linux: PR_SET_PDEATHSIG).
type Child struct {
	cmd  *exec.Cmd
	done chan struct{}
	err  error
}

func StartChild(args []string) (*Child, error) {
	if len(args) == 0 {
		return nil, errors.New("no command after --")
	}
	cmd := exec.Command(args[0], args[1:]...)
	cmd.Stdin = nil
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	cmd.SysProcAttr = childAttr()
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	c := &Child{cmd: cmd, done: make(chan struct{})}
	go func() {
		c.err = cmd.Wait()
		close(c.done)
	}()
	return c, nil
}

// Done is closed when the child has exited.
func (c *Child) Done() <-chan struct{} { return c.done }

// ExitCode is what loopdb-tls exits with after the child: the child's own
// status if it failed, 1 if it stopped on its own with 0 (a database that
// stops by itself is a failure here too), 128+N for death by signal N.
func (c *Child) ExitCode() int {
	var ee *exec.ExitError
	if errors.As(c.err, &ee) {
		if ws, ok := ee.Sys().(syscall.WaitStatus); ok && ws.Signaled() {
			return 128 + int(ws.Signal())
		}
		if code := ee.ExitCode(); code > 0 {
			return code
		}
	}
	return 1
}

func (c *Child) String() string {
	if c.err == nil {
		return "exited with status 0"
	}
	return c.err.Error()
}

// Stop asks the child to stop (SIGTERM), and kills it after grace.
func (c *Child) Stop(grace time.Duration) {
	select {
	case <-c.done:
		return
	default:
	}
	c.cmd.Process.Signal(syscall.SIGTERM)
	select {
	case <-c.done:
	case <-time.After(grace):
		c.cmd.Process.Kill()
		<-c.done
	}
}

// WaitBackend probes the backend until it answers, the child dies, or
// limit passes. It returns whether the backend wants a password.
func WaitBackend(addr string, child *Child, limit time.Duration) (bool, error) {
	deadline := time.Now().Add(limit)
	for {
		need, err := BackendRequiresPassword(addr)
		if err == nil {
			return need, nil
		}
		if child == nil {
			return false, err
		}
		select {
		case <-child.Done():
			return false, fmt.Errorf("backend command %s before it answered", child)
		case <-time.After(100 * time.Millisecond):
		}
		if time.Now().After(deadline) {
			return false, fmt.Errorf("no answer within %v: %w", limit, err)
		}
	}
}
