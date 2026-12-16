package main

import (
	"errors"
	"fmt"
	"strconv"
	"strings"

	v1 "k8s.io/api/core/v1"
)

func imageRef(image string) string {
	host, path, ok := strings.Cut(image, "/")
	if ok {
		switch host {
		case "ghcr.io":
			return "ghcr:" + path
		case "docker.io", "index.docker.io":
			return "docker:" + path
		default:
			if strings.ContainsAny(host, ".:") || host == "localhost" {
				return "oci:" + image
			}
		}
	}
	return "docker:" + image
}

type spec struct {
	DNSSearch  []string          `json:"dns_search,omitempty"`
	Image      string            `json:"image"`
	Entrypoint []string          `json:"entrypoint,omitempty"`
	Command    []string          `json:"command,omitempty"`
	Env        map[string]string `json:"env,omitempty"`
	WorkingDir string            `json:"working_dir,omitempty"`
	User       string            `json:"user,omitempty"`
	CPUs       string            `json:"cpus,omitempty"`
	Memory     string            `json:"mem_limit,omitempty"`
	Restart    string            `json:"restart"`
	Labels     map[string]string `json:"labels,omitempty"`
}

func (services *services) translate(pod *v1.Pod) (spec, error) {
	p := pod.Spec
	switch {
	case len(p.Containers) != 1:
		return spec{}, fmt.Errorf("isb requires exactly one app container, got %d", len(p.Containers))
	case len(p.InitContainers) > 0 || len(p.EphemeralContainers) > 0:
		return spec{}, errors.New("isb does not support init or ephemeral containers")
	case p.HostNetwork || p.HostPID || p.HostIPC:
		return spec{}, errors.New("isb does not support hostNetwork, hostPID or hostIPC")
	}
	for _, vol := range p.Volumes {
		// Kubernetes injects this projection into ordinary pods. Token projection is phase 1.
		if vol.Projected == nil || !strings.HasPrefix(vol.Name, "kube-api-access-") {
			return spec{}, fmt.Errorf("isb does not support volume %q (including hostPath)", vol.Name)
		}
	}
	c := p.Containers[0]
	if len(c.EnvFrom) > 0 {
		return spec{}, errors.New("isb does not support envFrom")
	}
	if c.LivenessProbe != nil || c.ReadinessProbe != nil || c.StartupProbe != nil {
		return spec{}, errors.New("isb does not support Kubernetes probes")
	}
	s := spec{Image: imageRef(c.Image), Entrypoint: c.Command, Command: c.Args, WorkingDir: c.WorkingDir, Labels: pod.Labels, Env: services.env(pod), DNSSearch: []string{pod.Namespace + "." + clusterSuffix, clusterSuffix, "cluster.local"}}
	var uid *int64
	if p.SecurityContext != nil {
		uid = p.SecurityContext.RunAsUser
	}
	if sc := c.SecurityContext; sc != nil {
		if sc.Privileged != nil && *sc.Privileged {
			return spec{}, errors.New("isb does not support privileged containers")
		}
		if sc.RunAsUser != nil {
			uid = sc.RunAsUser
		}
	}
	if uid != nil {
		s.User = strconv.FormatInt(*uid, 10)
	}
	for _, e := range c.Env {
		if e.ValueFrom != nil {
			return spec{}, fmt.Errorf("isb does not support valueFrom for %s", e.Name)
		}
		s.Env[e.Name] = e.Value
	}
	// Quantity.Value rounds up to the whole CPUs that isb allocates.
	if cpu := c.Resources.Limits.Cpu(); cpu.Sign() > 0 {
		s.CPUs = strconv.FormatInt(cpu.Value(), 10)
	}
	if mem := c.Resources.Limits.Memory(); mem.Sign() > 0 {
		s.Memory = strconv.FormatInt(mem.Value(), 10)
	}
	switch p.RestartPolicy {
	case v1.RestartPolicyAlways, "":
		s.Restart = "always"
	case v1.RestartPolicyOnFailure:
		s.Restart = "on-failure"
	case v1.RestartPolicyNever:
		s.Restart = "no"
	default:
		return spec{}, fmt.Errorf("unsupported restartPolicy %q", p.RestartPolicy)
	}
	return s, nil
}
