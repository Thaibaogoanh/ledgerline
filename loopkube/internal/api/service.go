package api

import (
	"fmt"
	"net"
	"regexp"
	"sort"
	"strings"
)

// ServiceSpec: a stable name and port for the Ready pods its selector
// matches. Each node's proxy listens on <service IP>:Port and forwards to
// TargetPort of those pods; the pods find the service by name through
// /etc/hosts. Port is unique in the cluster: every service shares the one
// service IP of a node, so two services on one port could not both listen.
type ServiceSpec struct {
	Selector   map[string]string `json:"selector"`
	Port       int               `json:"port"`
	TargetPort int               `json:"targetPort,omitempty"` // default: Port
}

func (s ServiceSpec) Target() int {
	if s.TargetPort == 0 {
		return s.Port
	}
	return s.TargetPort
}

func (s ServiceSpec) Validate() error {
	if len(s.Selector) == 0 {
		// Kubernetes allows it (endpoints managed by hand); loopkube has
		// no use for that yet, and an empty selector would match every pod.
		return fmt.Errorf("selector is required")
	}
	if s.Port < 1 || s.Port > 65535 {
		return fmt.Errorf("port must be 1 to 65535")
	}
	if s.TargetPort < 0 || s.TargetPort > 65535 {
		return fmt.Errorf("targetPort must be 1 to 65535 (0: the same as port)")
	}
	return nil
}

// Matches says whether a pod with these labels is selected.
func (s ServiceSpec) Matches(labels map[string]string) bool {
	for k, v := range s.Selector {
		if got, ok := labels[k]; !ok || got != v {
			return false
		}
	}
	return true
}

// EndpointAddress is one Ready pod behind a service.
type EndpointAddress struct {
	IP   string `json:"ip"`
	Port int    `json:"port"`
	Pod  string `json:"pod"`
	Node string `json:"node"`
}

// EndpointsSpec is written by the endpoints controller: the object has the
// service's name, and its addresses are sorted by pod name.
type EndpointsSpec struct {
	Addresses []EndpointAddress `json:"addresses"`
}

func (e EndpointsSpec) Validate() error {
	for _, a := range e.Addresses {
		if ip := net.ParseIP(a.IP); ip == nil || ip.To4() == nil {
			return fmt.Errorf("address %q is not an IPv4 address", a.IP)
		}
		if a.Port < 1 || a.Port > 65535 {
			return fmt.Errorf("address %s: port must be 1 to 65535", a.IP)
		}
	}
	if !sort.SliceIsSorted(e.Addresses, func(i, j int) bool { return e.Addresses[i].Pod < e.Addresses[j].Pod }) {
		return fmt.Errorf("addresses must be sorted by pod")
	}
	return nil
}

// A secret key becomes a file name in the pod (/<mountPath>/<key>).
var secretKey = regexp.MustCompile(`^[-._a-zA-Z0-9]+$`)

// ValidSecretData checks a Secret's keys; the values are never looked at,
// and never quoted in an error.
func ValidSecretData(data map[string]string) error {
	for k := range data {
		if len(k) > 253 || !secretKey.MatchString(k) || k == "." || k == ".." || strings.HasPrefix(k, "..") {
			return fmt.Errorf("secret key %q must be letters, digits, '-', '_' and '.', not starting with '..'", k)
		}
	}
	return nil
}
