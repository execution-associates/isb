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
	Containers   []initSpec        `json:"containers,omitempty"`
	RegistryAuth map[string]string `json:"registry_auth,omitempty"`
	Ports        []int32           `json:"ports,omitempty"`
	Stdin        bool              `json:"stdin,omitempty"`
	TTY          bool              `json:"tty,omitempty"`
	Init         []initSpec        `json:"init_containers,omitempty"`
	EmptyDirs    []podVolume       `json:"empty_dirs,omitempty"`
	DNSSearch    []string          `json:"dns_search,omitempty"`
	Hostname     string            `json:"hostname,omitempty"`
	Subdomain    string            `json:"subdomain,omitempty"`
	probes
	Image        string            `json:"image,omitempty"`
	Entrypoint   []string          `json:"entrypoint,omitempty"`
	Command      []string          `json:"command,omitempty"`
	AppendArgs   bool              `json:"append_args,omitempty"`
	PreferCached bool              `json:"prefer_cached,omitempty"`
	Env          map[string]string `json:"env,omitempty"`
	WorkingDir   string            `json:"working_dir,omitempty"`
	User         string            `json:"user,omitempty"`
	CPUs         string            `json:"cpus,omitempty"`
	Memory       string            `json:"mem_limit,omitempty"`
	Restart      string            `json:"restart"`
	Labels       map[string]string `json:"labels,omitempty"`
	Files        []podFile         `json:"files,omitempty"`
	Dirs         []podDir          `json:"dirs,omitempty"`
	Volumes      []podVolume       `json:"volumes,omitempty"`
}

func (services *services) translate(pod *v1.Pod) (spec, error) {
	return services.translateContainer(pod, false)
}

func (services *services) translateContainer(pod *v1.Pod, vm bool) (spec, error) {
	p := pod.Spec
	switch {
	case podVM(pod):
		return services.multi(pod)
	case len(p.Containers) == 0:
		return spec{}, fmt.Errorf("isb requires at least one app container, got %d", len(p.Containers))
	case len(p.EphemeralContainers) > 0:
		return spec{}, errors.New("isb does not support ephemeral containers")
	case p.HostNetwork || p.HostPID || p.HostIPC:
		return spec{}, errors.New("isb does not support hostNetwork, hostPID or hostIPC")
	}
	if err := validateVolumes(pod, vm); err != nil {
		return spec{}, err
	}
	c := p.Containers[0]
	s := spec{Image: imageRef(c.Image), Entrypoint: c.Command, Command: c.Args, WorkingDir: c.WorkingDir, Labels: pod.Labels, Env: services.env(pod), DNSSearch: []string{pod.Namespace + "." + clusterSuffix, clusterSuffix, "cluster.local"}}
	s.Hostname, s.Subdomain = p.Hostname, p.Subdomain
	s.AppendArgs = len(c.Command) == 0 && len(c.Args) > 0
	s.PreferCached = c.ImagePullPolicy == v1.PullIfNotPresent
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
	if err := validateEnv(pod); err != nil {
		return spec{}, err
	}
	for _, e := range c.Env {
		if e.ValueFrom != nil {
			continue
		}
		s.Env[e.Name] = e.Value
	}
	if err := s.configure(c, &p); err != nil {
		return spec{}, err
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
	return services.withInit(pod, s)
}

func validateEnv(pod *v1.Pod) error {
	for _, e := range pod.Spec.Containers[0].Env {
		r := e.ValueFrom
		if r == nil || r.SecretKeyRef != nil || r.ConfigMapKeyRef != nil {
			continue
		}
		if r.FieldRef == nil {
			return errors.New("unsupported valueFrom source")
		}
		if _, err := field(pod, r.FieldRef.FieldPath); err != nil {
			return err
		}
	}
	return nil
}
