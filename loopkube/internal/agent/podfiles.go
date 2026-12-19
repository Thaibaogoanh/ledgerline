package agent

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"loopkube/internal/api"
)

// Each pod's container has a directory <PodRoot>/<container id> while it
// exists, for what the agent writes for it:
//
//	hosts                  mounted read-only at /etc/hosts
//	secrets/<volume>/<key> one secret volume, mounted read-only
//
// PodRoot should be a tmpfs (the default, /run/loopkube/pods, is): secret
// values are never written to a disk. The agent refuses to write a secret
// anywhere else.

var secretsRes, _ = api.ResourceByPlural("secrets")

// podDir makes the pod's directory. id is a ContainerID (checked), so the
// path stays under PodRoot.
func (a *Agent) podDir(id string) (string, error) {
	if err := ownID(id); err != nil {
		return "", err
	}
	if err := os.MkdirAll(a.cfg.PodRoot, 0o700); err != nil {
		return "", err
	}
	dir := filepath.Join(a.cfg.PodRoot, id)
	if err := os.Mkdir(dir, 0o700); err != nil && !os.IsExist(err) {
		return "", err
	}
	return dir, nil
}

// mounts resolves everything a pod's container mounts: its /etc/hosts,
// its data volumes and its secret volumes. Secret values go from the API
// server to files; they never appear in an argument, the environment, a
// log line or an error.
func (a *Agent) mounts(ctx context.Context, pod *api.Object, spec *api.PodSpec) ([]Mount, error) {
	id := ContainerID(pod.Metadata.UID)
	dir, err := a.podDir(id)
	if err != nil {
		return nil, err
	}
	hosts := filepath.Join(dir, "hosts")
	if err := writeInPlace(hosts, a.hostsFile(pod.Metadata.Namespace)); err != nil {
		return nil, err
	}
	out := []Mount{{Host: hosts, Path: api.HostsPath, ReadOnly: true}}

	var data []api.PodVolume
	for _, v := range spec.Volumes {
		if v.Secret == "" {
			data = append(data, v)
		}
	}
	dataMounts, err := a.volumes(pod.Metadata.Namespace, data)
	if err != nil {
		return nil, err
	}
	out = append(out, dataMounts...)
	for _, v := range spec.Volumes {
		if v.Secret == "" {
			continue
		}
		host, err := a.secretVolume(ctx, dir, pod.Metadata.Namespace, v)
		if err != nil {
			return nil, err
		}
		out = append(out, Mount{Host: host, Path: v.MountPath, ReadOnly: true})
	}
	return out, nil
}

// secretVolume writes one secret volume afresh: a key removed from the
// Secret is gone after the next start.
func (a *Agent) secretVolume(ctx context.Context, podDir, namespace string, v api.PodVolume) (string, error) {
	if api.ValidNamespace(v.Name) != nil || api.ValidName(v.Secret) != nil {
		return "", fmt.Errorf("secret volume %q: bad name", v.Name)
	}
	if err := a.cfg.PodRootCheck(a.cfg.PodRoot); err != nil {
		return "", fmt.Errorf("secret volume %s: %w", v.Name, err)
	}
	secret, err := a.cfg.Client.Get(ctx, secretsRes, namespace, v.Secret)
	if err != nil {
		// The API server's message names the secret, never its data.
		return "", fmt.Errorf("secret %s/%s for volume %s: %w", namespace, v.Secret, v.Name, err)
	}
	if err := api.ValidSecretData(secret.Data); err != nil {
		return "", fmt.Errorf("secret %s/%s: %w", namespace, v.Secret, err)
	}
	base := filepath.Join(podDir, "secrets")
	if err := os.MkdirAll(base, 0o700); err != nil {
		return "", err
	}
	dir := filepath.Join(base, v.Name)
	if err := os.RemoveAll(dir); err != nil {
		return "", err
	}
	// 0755 and 0444: readable by any user inside the container, like
	// Kubernetes' default 0644; nobody on the host gets past the 0700
	// directories above.
	if err := os.Mkdir(dir, 0o755); err != nil {
		return "", err
	}
	for k, value := range secret.Data {
		f, err := os.OpenFile(filepath.Join(dir, k), os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o444)
		if err != nil {
			return "", fmt.Errorf("secret %s/%s key %s: %w", namespace, v.Secret, k, err)
		}
		_, err = f.WriteString(value)
		if cerr := f.Close(); err == nil {
			err = cerr
		}
		if err != nil {
			return "", fmt.Errorf("secret %s/%s key %s: write failed", namespace, v.Secret, k)
		}
	}
	return dir, nil
}

// hostsFile: localhost, then every service of the namespace at the
// service IP, as <name> and <name>.<namespace>.
func (a *Agent) hostsFile(namespace string) []byte {
	var names []string
	for _, svc := range a.svcs.Items() {
		if svc.Metadata.Namespace == namespace {
			names = append(names, svc.Metadata.Name)
		}
	}
	sort.Strings(names)
	var b bytes.Buffer
	b.WriteString("127.0.0.1\tlocalhost\n::1\tlocalhost\n")
	for _, n := range names {
		fmt.Fprintf(&b, "%s\t%s %s.%s\n", a.cfg.ServiceIP, n, n, namespace)
	}
	return b.Bytes()
}

// writeInPlace replaces a file's content without replacing the file: the
// running container has it bind-mounted, which pins the inode, so a
// rename would leave the container with the old content.
func writeInPlace(path string, content []byte) error {
	if old, err := os.ReadFile(path); err == nil && bytes.Equal(old, content) {
		return nil
	}
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		return err
	}
	_, err = f.Write(content)
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	return err
}

// refreshHosts brings the hosts file of every running pod up to date (a
// service was added or removed).
func (a *Agent) refreshHosts(mine map[string]*api.Object, running map[string]Container) error {
	for id, pod := range mine {
		if c, ok := running[id]; !ok || !c.Running {
			continue
		}
		path := filepath.Join(a.cfg.PodRoot, id, "hosts")
		if _, err := os.Stat(path); err != nil {
			continue // a container started by an older agent
		}
		if err := writeInPlace(path, a.hostsFile(pod.Metadata.Namespace)); err != nil {
			return err
		}
	}
	return nil
}

// sweepPodDirs removes the directories of containers that are gone. Only
// names that are ContainerIDs are touched: PodRoot may be shared.
func (a *Agent) sweepPodDirs(keep map[string]bool) error {
	entries, err := os.ReadDir(a.cfg.PodRoot)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		return err
	}
	var errs []string
	for _, e := range entries {
		if keep[e.Name()] || ownID(e.Name()) != nil {
			continue
		}
		if err := os.RemoveAll(filepath.Join(a.cfg.PodRoot, e.Name())); err != nil {
			errs = append(errs, err.Error())
		}
	}
	if len(errs) > 0 {
		return fmt.Errorf("remove pod directories: %s", strings.Join(errs, "; "))
	}
	return nil
}
