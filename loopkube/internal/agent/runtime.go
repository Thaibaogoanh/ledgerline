package agent

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"time"

	"loopkube/internal/api"
)

// Prefix marks loopkube's containers; the agent never touches others.
const Prefix = "lk-"

// ContainerID names a pod's container after the pod's uid, not its name:
// a pod deleted and created again with the same name is another pod, and
// must not inherit the old container.
func ContainerID(podUID string) string { return Prefix + podUID }

// StartOptions: what the agent resolved for a pod's container besides its
// spec.
type StartOptions struct {
	// Hostname inside the container: the pod's name, like Kubernetes.
	Hostname string
	// Mounts: /etc/hosts, the volumes and the secret volumes.
	Mounts []Mount
}

// PodHostname is a pod's name as a hostname: at most 63 characters, not
// ending in '-' or '.' (pod names are DNS subdomains, so the rest holds).
func PodHostname(name string) string {
	if len(name) > 63 {
		name = name[:63]
	}
	return strings.TrimRight(name, "-.")
}

// Mount is a pod volume on this node: Host is mounted at Path.
type Mount struct {
	Host     string
	Path     string
	ReadOnly bool
}

type Container struct {
	ID         string
	Running    bool // false: created but not started, or stopped
	Exited     bool
	ExitCode   int // valid when Exited; -1 when unknown (monitor lost)
	OOMKilled  bool
	IP         string
	StartedAt  time.Time
	FinishedAt time.Time
}

// Runtime is what the agent needs from a container runtime.
type Runtime interface {
	// List returns loopkube's containers on this node.
	List(ctx context.Context) ([]Container, error)
	// Start creates and starts the container for a pod, with the pod's
	// volumes already resolved to host paths.
	Start(ctx context.Context, id string, spec *api.PodSpec, opts StartOptions) error
	// Remove kills the container if it runs, then deletes it. Removing a
	// container that does not exist is not an error.
	Remove(ctx context.Context, id string) error
	// Exec runs a command inside a running container and returns its exit
	// status.
	Exec(ctx context.Context, id string, cmd []string) (int, error)
}

// ErrNoExec: this runtime cannot run a command in a container.
var ErrNoExec = errors.New("the runtime cannot exec in a container")

// Loopbox drives the loopbox binary. The agent is root (loopbox needs
// root), so mistakes here are mistakes on the host: every name passed to
// loopbox is a ContainerID checked by ownID, and arguments go as an argv,
// never through a shell.
type Loopbox struct {
	Binary string // path to loopbox
	Root   string // --root, state of the containers ("" = loopbox's default)
	Store  string // --store, the images ("" = loopbox's default)
	// Net is the --net mode for pods: bridge by default.
	Net string
}

func (l *Loopbox) run(ctx context.Context, args ...string) ([]byte, error) {
	var global []string
	if l.Root != "" {
		global = append(global, "--root", l.Root)
	}
	if l.Store != "" {
		global = append(global, "--store", l.Store)
	}
	cmd := exec.CommandContext(ctx, l.Binary, append(global, args...)...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		return out, fmt.Errorf("loopbox %s: %v: %s", args[0], err, strings.TrimSpace(stderr.String()))
	}
	return out, nil
}

func ownID(id string) error {
	rest, ok := strings.CutPrefix(id, Prefix)
	if !ok || rest == "" || len(id) > 63 {
		return fmt.Errorf("%q is not a loopkube container", id)
	}
	for _, r := range rest {
		if !(r >= 'a' && r <= 'f' || r >= '0' && r <= '9' || r == '-') {
			return fmt.Errorf("%q is not a loopkube container", id)
		}
	}
	return nil
}

func (l *Loopbox) List(ctx context.Context) ([]Container, error) {
	out, err := l.run(ctx, "ps")
	if err != nil {
		return nil, err
	}
	var list []Container
	sc := bufio.NewScanner(bytes.NewReader(out))
	sc.Scan() // header
	for sc.Scan() {
		fields := strings.Fields(sc.Text())
		if len(fields) == 0 || ownID(fields[0]) != nil {
			continue
		}
		c, err := l.state(ctx, fields[0])
		if err != nil {
			continue // deleted between ps and state
		}
		list = append(list, c)
	}
	return list, nil
}

func (l *Loopbox) state(ctx context.Context, id string) (Container, error) {
	out, err := l.run(ctx, "state", id)
	if err != nil {
		return Container{}, err
	}
	kv := map[string]string{}
	for _, line := range strings.Split(string(out), "\n") {
		if k, v, ok := strings.Cut(line, "="); ok {
			kv[k] = v
		}
	}
	c := Container{ID: id, IP: kv["ip"], OOMKilled: kv["oom_killed"] == "true"}
	c.Running = kv["status"] == "running"
	if kv["status"] == "stopped" {
		c.Exited = true
		c.ExitCode = -1
		if kv["monitor_lost"] != "true" {
			if n, err := strconv.Atoi(kv["exit_code"]); err == nil {
				c.ExitCode = n
			}
		}
	}
	if n, err := strconv.ParseInt(kv["started"], 10, 64); err == nil {
		c.StartedAt = time.Unix(n, 0)
	}
	if n, err := strconv.ParseInt(kv["finished"], 10, 64); err == nil {
		c.FinishedAt = time.Unix(n, 0)
	}
	return c, nil
}

func (l *Loopbox) Start(ctx context.Context, id string, spec *api.PodSpec, opts StartOptions) error {
	if err := ownID(id); err != nil {
		return err
	}
	if _, err := l.run(ctx, l.createArgs(id, spec, opts)...); err != nil {
		return err
	}
	if _, err := l.run(ctx, "start", id); err != nil {
		l.Remove(context.WithoutCancel(ctx), id)
		return err
	}
	return nil
}

// createArgs is the `loopbox create` command line for a pod.
func (l *Loopbox) createArgs(id string, spec *api.PodSpec, opts StartOptions) []string {
	net := l.Net
	if net == "" {
		net = "bridge"
	}
	args := []string{"create", "--name", id, "--image", spec.Image, "--net", net}
	if opts.Hostname != "" {
		args = append(args, "--hostname", opts.Hostname)
	}
	{
		r := spec.Resources
		if r.MemoryBytes > 0 {
			args = append(args, "--memory", strconv.FormatInt(r.MemoryBytes, 10))
		}
		if r.MilliCPU > 0 {
			args = append(args, "--cpus", strconv.FormatFloat(float64(r.MilliCPU)/1000, 'f', 3, 64))
		}
		if r.Pids > 0 {
			args = append(args, "--pids", strconv.FormatInt(r.Pids, 10))
		}
	}
	for _, k := range sortedKeys(spec.Env) {
		args = append(args, "--env", k+"="+spec.Env[k])
	}
	for _, m := range opts.Mounts {
		v := m.Host + ":" + m.Path
		if m.ReadOnly {
			v += ":ro"
		}
		args = append(args, "--volume", v)
	}
	args = append(args, "--")
	return append(args, spec.Command...)
}

func (l *Loopbox) Remove(ctx context.Context, id string) error {
	if err := ownID(id); err != nil {
		return err
	}
	if _, err := l.run(ctx, "delete", "--force", id); err != nil {
		if strings.Contains(err.Error(), "no container named") {
			return nil
		}
		return err
	}
	return nil
}

// Exec runs `loopbox exec`: the command gets the container's namespaces,
// cgroup, user, capabilities and seccomp filter. When ctx ends (a probe's
// timeout), loopbox exec is killed and its child dies with it.
func (l *Loopbox) Exec(ctx context.Context, id string, cmd []string) (int, error) {
	if err := ownID(id); err != nil {
		return -1, err
	}
	if len(cmd) == 0 {
		return -1, errors.New("exec: no command")
	}
	var global []string
	if l.Root != "" {
		global = append(global, "--root", l.Root)
	}
	args := append(append(global, "exec", id, "--"), cmd...)
	c := exec.CommandContext(ctx, l.Binary, args...)
	err := c.Run() // probe output is not kept
	var exitErr *exec.ExitError
	switch {
	case err == nil:
		return 0, nil
	case ctx.Err() != nil:
		return -1, ctx.Err()
	case errors.As(err, &exitErr):
		return exitErr.ExitCode(), nil
	default:
		return -1, err
	}
}

func sortedKeys(m map[string]string) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
