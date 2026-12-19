package api

import (
	"encoding/json"
	"fmt"
)

// PodSpec is what a pod should run. One container per pod (see
// docs/loopkube/02 for why, and what a sidecar needs).
type PodSpec struct {
	NodeName string `json:"nodeName,omitempty"`
	// Image is a loopbox image: a tag or sha256:... in the node's store.
	Image   string            `json:"image"`
	Command []string          `json:"command,omitempty"`
	Env     map[string]string `json:"env,omitempty"`
	// RestartPolicy: Always (default), OnFailure or Never.
	RestartPolicy  string            `json:"restartPolicy,omitempty"`
	Resources      Amounts           `json:"resources,omitempty"`
	LivenessProbe  *Probe            `json:"livenessProbe,omitempty"`
	ReadinessProbe *Probe            `json:"readinessProbe,omitempty"`
	NodeSelector   map[string]string `json:"nodeSelector,omitempty"`
	Volumes        []PodVolume       `json:"volumes,omitempty"`
}

// Amounts are requests the scheduler counts and limits loopbox enforces:
// loopkube makes them the same number, like a Kubernetes "Guaranteed" pod.
type Amounts struct {
	MilliCPU    int64 `json:"milliCPU,omitempty"`
	MemoryBytes int64 `json:"memoryBytes,omitempty"`
	Pids        int64 `json:"pids,omitempty"`
}

// Probe checks a container. Exactly one of TCPPort and Exec.
type Probe struct {
	TCPPort int `json:"tcpPort,omitempty"`
	// Exec runs in the container (loopbox exec); exit 0 is success.
	Exec                []string `json:"exec,omitempty"`
	InitialDelaySeconds int      `json:"initialDelaySeconds,omitempty"`
	PeriodSeconds       int      `json:"periodSeconds,omitempty"`    // default 10
	TimeoutSeconds      int      `json:"timeoutSeconds,omitempty"`   // default 1
	FailureThreshold    int      `json:"failureThreshold,omitempty"` // default 3
}

const (
	PodPending   = "Pending"
	PodRunning   = "Running"
	PodSucceeded = "Succeeded"
	PodFailed    = "Failed"
)

type PodStatus struct {
	Phase   string `json:"phase,omitempty"`
	Reason  string `json:"reason,omitempty"` // CrashLoopBackOff, OOMKilled, ImageError, Unschedulable...
	Message string `json:"message,omitempty"`
	PodIP   string `json:"podIP,omitempty"`
	Ready   bool   `json:"ready"`
	// RestartCount is how many times the agent started the container again.
	RestartCount int    `json:"restartCount"`
	StartedAt    string `json:"startedAt,omitempty"`
	// LastExitCode of the previous run; -1 when it is not known.
	LastExitCode *int   `json:"lastExitCode,omitempty"`
	LastFinished string `json:"lastFinishedAt,omitempty"`
	// NextRestartAt is set while in CrashLoopBackOff.
	NextRestartAt string `json:"nextRestartAt,omitempty"`
}

type NodeSpec struct {
	Unschedulable bool `json:"unschedulable,omitempty"`
}

type NodeStatus struct {
	Capacity Amounts `json:"capacity"`
	MaxPods  int64   `json:"maxPods,omitempty"`
	// HeartbeatTime is the agent's lease: RFC 3339 with nanoseconds, by
	// the agent's clock. The node lifecycle controller (B4) declares the
	// node NotReady when it is too old.
	HeartbeatTime string `json:"heartbeatTime,omitempty"`
	Ready         bool   `json:"ready"`
	Address       string `json:"address,omitempty"`
	AgentVersion  string `json:"agentVersion,omitempty"`
	// NotReadySince is set by the node lifecycle controller when the lease
	// expires (RFC 3339, its clock); the agent's next renewal clears it.
	NotReadySince string `json:"notReadySince,omitempty"`
	Message       string `json:"message,omitempty"`
}

// Decode reads a typed spec or status; empty means the zero value.
func Decode[T any](raw json.RawMessage) (T, error) {
	var v T
	if len(raw) == 0 || string(raw) == "null" {
		return v, nil
	}
	if err := json.Unmarshal(raw, &v); err != nil {
		return v, fmt.Errorf("decode %T: %w", v, err)
	}
	return v, nil
}

// Encode is json.Marshal for values that always marshal.
func Encode(v any) json.RawMessage {
	b, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	return b
}

// Validate checks what the agent relies on.
func (s *PodSpec) Validate() error {
	if s.Image == "" {
		return fmt.Errorf("spec.image is required")
	}
	switch s.RestartPolicy {
	case "", "Always", "OnFailure", "Never":
	default:
		return fmt.Errorf("spec.restartPolicy must be Always, OnFailure or Never")
	}
	for _, p := range []*Probe{s.LivenessProbe, s.ReadinessProbe} {
		if p != nil && (p.TCPPort == 0) == (len(p.Exec) == 0) {
			return fmt.Errorf("a probe needs exactly one of tcpPort and exec")
		}
		if p != nil && (p.TCPPort < 0 || p.TCPPort > 65535) {
			return fmt.Errorf("probe tcpPort out of range")
		}
	}
	if s.Resources.MilliCPU < 0 || s.Resources.MemoryBytes < 0 || s.Resources.Pids < 0 {
		return fmt.Errorf("resources cannot be negative")
	}
	return validateVolumes(s.Volumes)
}

func (s *PodSpec) Policy() string {
	if s.RestartPolicy == "" {
		return "Always"
	}
	return s.RestartPolicy
}
