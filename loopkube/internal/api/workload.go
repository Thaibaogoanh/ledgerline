package api

import (
	"fmt"
	"strings"
)

// PodVolume is node-local storage for a pod: the agent keeps the
// directory <volume root>/<namespace>/<name> on its node and mounts it at
// MountPath (loopbox --volume). The data stays on that node when the pod
// is deleted; a later pod with the same volume name, on the same node,
// finds it.
//
// With Secret set it is a secret volume instead: one file per key of that
// Secret (same namespace), written by the agent to a tmpfs and mounted
// read-only. It lives as long as the pod's container.
type PodVolume struct {
	Name      string `json:"name"`
	MountPath string `json:"mountPath"`
	ReadOnly  bool   `json:"readOnly,omitempty"`
	Secret    string `json:"secret,omitempty"`
}

// HostsPath is where the agent mounts the pod's hosts file (the services'
// names); no volume may take it.
const HostsPath = "/etc/hosts"

// NodeNameKey in a nodeSelector matches the node's name, not a label. A
// node can change its own labels; it cannot change its name, so a pin made
// with this key cannot be stolen by a node that claims a label.
const NodeNameKey = "loopkube/node-name"

// PodTemplate is what a controller stamps pods from.
type PodTemplate struct {
	Labels map[string]string `json:"labels,omitempty"`
	Spec   PodSpec           `json:"spec"`
}

type ReplicaSetSpec struct {
	Replicas int `json:"replicas"`
	// Selector must match the template's labels: it is how people (and
	// B5's Services) find the pods.
	Selector map[string]string `json:"selector"`
	Template PodTemplate       `json:"template"`
}

type ReplicaSetStatus struct {
	Replicas           int   `json:"replicas"`
	ReadyReplicas      int   `json:"readyReplicas"`
	ObservedGeneration int64 `json:"observedGeneration,omitempty"`
}

type StatefulSetSpec struct {
	Replicas int         `json:"replicas"`
	Template PodTemplate `json:"template"`
	// VolumeMount, if set, gives each pod <set>-<i> its own volume named
	// <set>-<i>, mounted there.
	VolumeMount string `json:"volumeMount,omitempty"`
}

type StatefulSetStatus struct {
	Replicas      int `json:"replicas"`
	ReadyReplicas int `json:"readyReplicas"`
	// Nodes pins each ordinal to the node its first pod ran on: its volume
	// lives there, so every later pod of that ordinal goes there too. To
	// move one, copy the data and remove its entry (an admin, by /status).
	Nodes              map[string]string `json:"nodes,omitempty"`
	ObservedGeneration int64             `json:"observedGeneration,omitempty"`
}

// JobSpec: run a pod to completion once. The controller keeps one
// unfinished pod for the job: one deleted, or evicted from a lost node, is
// replaced. Like a Kubernetes Job, a pod may therefore run more than once
// (the first one may have been half way when its node was lost): the
// work must be safe to repeat.
type JobSpec struct {
	// BackoffLimit: how many Failed pods the job tolerates; one more and
	// it fails. Unset means 6, as in Kubernetes. Only restartPolicy Never
	// gives Failed pods; OnFailure restarts the container in place.
	BackoffLimit *int        `json:"backoffLimit,omitempty"`
	Template     PodTemplate `json:"template"`
}

// DefaultBackoffLimit is Kubernetes' default for spec.backoffLimit.
const DefaultBackoffLimit = 6

func (s *JobSpec) Limit() int {
	if s.BackoffLimit == nil {
		return DefaultBackoffLimit
	}
	return *s.BackoffLimit
}

const (
	JobComplete = "Complete"
	JobFailed   = "Failed"
)

type JobStatus struct {
	Active    int `json:"active"`
	Succeeded int `json:"succeeded"`
	Failed    int `json:"failed"`
	// Condition is set once, to Complete or Failed, and never changes:
	// a finished job starts nothing more, whatever happens to its pods.
	Condition          string `json:"condition,omitempty"`
	ObservedGeneration int64  `json:"observedGeneration,omitempty"`
}

func (s *JobSpec) Validate() error {
	if s.BackoffLimit != nil && *s.BackoffLimit < 0 {
		return fmt.Errorf("backoffLimit cannot be negative")
	}
	t := &s.Template
	if t.Spec.NodeName != "" {
		return fmt.Errorf("template.spec.nodeName must be empty: the scheduler places the pods")
	}
	// A pod that always restarts never completes.
	if p := t.Spec.Policy(); p != "OnFailure" && p != "Never" {
		return fmt.Errorf("template.spec.restartPolicy must be OnFailure or Never")
	}
	if err := t.Spec.Validate(); err != nil {
		return fmt.Errorf("template.spec: %v", err)
	}
	return nil
}

// validPath: absolute, no empty, "." or ".." parts, not / and not under
// /proc or /dev (loopbox refuses the same).
func validPath(p string) error {
	if !strings.HasPrefix(p, "/") || p == "/" {
		return fmt.Errorf("%q must be an absolute path other than /", p)
	}
	for _, c := range strings.Split(p[1:], "/") {
		if c == "" || c == "." || c == ".." {
			return fmt.Errorf("%q must not have empty, '.' or '..' parts", p)
		}
	}
	for _, dir := range []string{"/proc", "/dev"} {
		if p == dir || strings.HasPrefix(p, dir+"/") {
			return fmt.Errorf("%q cannot be under %s", p, dir)
		}
	}
	return nil
}

func validateVolumes(vs []PodVolume) error {
	names, paths := map[string]bool{}, map[string]bool{}
	for _, v := range vs {
		if err := ValidNamespace(v.Name); err != nil {
			return fmt.Errorf("volume name: %v", err)
		}
		if err := validPath(v.MountPath); err != nil {
			return fmt.Errorf("volume %s: mountPath %v", v.Name, err)
		}
		if v.MountPath == HostsPath {
			return fmt.Errorf("volume %s: %s is the agent's (the services' names)", v.Name, HostsPath)
		}
		if v.Secret != "" {
			if err := ValidName(v.Secret); err != nil {
				return fmt.Errorf("volume %s: secret %v", v.Name, err)
			}
		}
		if names[v.Name] || paths[v.MountPath] {
			return fmt.Errorf("volume %s or its mountPath appears twice", v.Name)
		}
		names[v.Name], paths[v.MountPath] = true, true
	}
	return nil
}

func validateTemplate(replicas int, t *PodTemplate) error {
	if replicas < 0 {
		return fmt.Errorf("replicas cannot be negative")
	}
	if t.Spec.NodeName != "" {
		return fmt.Errorf("template.spec.nodeName must be empty: the scheduler places the pods")
	}
	// A controller's pods are replaced, not restarted forever in place by
	// policy: like Kubernetes, only Always.
	if t.Spec.Policy() != "Always" {
		return fmt.Errorf("template.spec.restartPolicy must be Always")
	}
	if err := t.Spec.Validate(); err != nil {
		return fmt.Errorf("template.spec: %v", err)
	}
	return nil
}

func (s *ReplicaSetSpec) Validate() error {
	if len(s.Selector) == 0 {
		return fmt.Errorf("selector is required")
	}
	for k, v := range s.Selector {
		if s.Template.Labels[k] != v {
			return fmt.Errorf("selector %s=%s does not match the template's labels", k, v)
		}
	}
	return validateTemplate(s.Replicas, &s.Template)
}

func (s *StatefulSetSpec) Validate() error {
	if s.VolumeMount != "" {
		if err := validPath(s.VolumeMount); err != nil {
			return fmt.Errorf("volumeMount %v", err)
		}
		for _, v := range s.Template.Spec.Volumes {
			if v.MountPath == s.VolumeMount {
				return fmt.Errorf("volumeMount %s is also a template volume", s.VolumeMount)
			}
		}
	}
	if _, pinned := s.Template.Spec.NodeSelector[NodeNameKey]; pinned {
		return fmt.Errorf("the template cannot use %s: the controller pins each pod", NodeNameKey)
	}
	return validateTemplate(s.Replicas, &s.Template)
}
