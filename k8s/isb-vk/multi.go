package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"slices"

	v1 "k8s.io/api/core/v1"
)

func podVM(p *v1.Pod) bool {
	return len(p.Spec.Containers) > 1 || len(p.Spec.Containers) == 1 && slices.ContainsFunc(p.Spec.InitContainers, func(c v1.Container) bool {
		return c.RestartPolicy != nil && *c.RestartPolicy == v1.ContainerRestartPolicyAlways
	})
}

// Isolate the container view for translation without changing pod identity.
func viewOf(p *v1.Pod, c v1.Container) *v1.Pod {
	v := *p
	v.Spec.Containers = []v1.Container{c}
	v.Spec.InitContainers = nil
	return &v
}

func (svc *services) multi(p *v1.Pod) (spec, error) {
	out := spec{Labels: p.Labels}
	names := map[string]bool{}
	for _, init := range []bool{false, true} {
		list := p.Spec.Containers
		if init {
			list = p.Spec.InitContainers
		}
		for _, c := range list {
			side := init && c.RestartPolicy != nil && *c.RestartPolicy == v1.ContainerRestartPolicyAlways
			if names[c.Name] || c.Name == "" || c.Image == "" || (!side && c.RestartPolicy != nil) || len(c.RestartPolicyRules) > 0 {
				return spec{}, fmt.Errorf("invalid container or restart policy for %q", c.Name)
			}
			names[c.Name] = true
			s, err := svc.translateContainer(viewOf(p, c), true)
			if err != nil {
				return spec{}, fmt.Errorf("container %q: %w", c.Name, err)
			}
			out.Restart, out.DNSSearch, out.Hostname, out.Subdomain = s.Restart, s.DNSSearch, s.Hostname, s.Subdomain
			s.Stdin, s.TTY = c.Stdin, c.TTY
			for _, port := range c.Ports {
				s.Ports = append(s.Ports, port.ContainerPort)
			}
			item := initSpec{Name: c.Name, Spec: s, Sidecar: side}
			if init {
				out.Init = append(out.Init, item)
			} else {
				out.Containers = append(out.Containers, item)
			}
		}
	}
	return out, nil
}

func (s *spec) each(p *v1.Pod, fn func(*v1.Pod, *spec) error) error {
	for i := range s.Init {
		if err := fn(stagePod(p, i), &s.Init[i].Spec); err != nil {
			return err
		}
	}
	for i := range s.Containers {
		if err := fn(viewOf(p, p.Spec.Containers[i]), &s.Containers[i].Spec); err != nil {
			return err
		}
	}
	return nil
}

func (v *projection) renderMulti(ctx context.Context, s *spec) error {
	return s.each(v.pod, func(p *v1.Pod, c *spec) error {
		copy := *v
		copy.pod = p
		// All emptyDirs have a shared name, even if only one container uses it.
		copy.vm = true
		return copy.render(ctx, c)
	})
}

func (m sources) resolveMulti(p *v1.Pod, s *spec) error {
	s.RegistryAuth = map[string]string{}
	for _, ref := range p.Spec.ImagePullSecrets {
		data, err := m.data(p.Namespace, sourceKey{true, ref.Name}, nil, false)
		if err != nil {
			return err
		}
		var config struct {
			Auths map[string]struct{ Auth, Username, Password string }
		}
		if raw, ok := data[v1.DockerConfigJsonKey]; ok {
			err = json.Unmarshal([]byte(raw), &config)
		} else {
			err = json.Unmarshal([]byte(data[v1.DockerConfigKey]), &config.Auths)
		}
		if err != nil {
			return errors.New("invalid image pull secret")
		}
		for host, a := range config.Auths {
			if a.Auth == "" {
				a.Auth = base64.StdEncoding.EncodeToString([]byte(a.Username + ":" + a.Password))
			}
			s.RegistryAuth[host] = a.Auth
		}
	}
	return s.each(p, func(view *v1.Pod, c *spec) error {
		if err := m.resolveEnv(view, c.Env); err != nil {
			return err
		}
		c.Entrypoint = expandArgs(c.Entrypoint, c.Env)
		c.Command = expandArgs(c.Command, c.Env)
		return nil
	})
}

func (r status) multiStatus(p *v1.Pod) v1.PodStatus {
	out := r.appStatus(p)
	out.ContainerStatuses = nil
	makeStatus := func(c v1.Container) v1.ContainerStatus {
		row := status{Phase: v1.PodPending}
		for _, item := range r.Containers {
			if item.Name == c.Name {
				row = item
				row.Phase = item.State
				row.Instance = r.Instance + "/" + c.Name
				break
			}
		}
		return row.appStatus(viewOf(p, c)).ContainerStatuses[0]
	}
	for _, c := range p.Spec.Containers {
		out.ContainerStatuses = append(out.ContainerStatuses, makeStatus(c))
	}
	for _, c := range p.Spec.InitContainers {
		cs := makeStatus(c)
		if c.RestartPolicy == nil {
			cs.Ready = cs.State.Terminated != nil && cs.State.Terminated.ExitCode == 0
		}
		out.InitContainerStatuses = append(out.InitContainerStatuses, cs)
	}
	if r.Initializing {
		for i := range out.Conditions {
			if out.Conditions[i].Type == v1.PodInitialized {
				out.Conditions[i].Status = v1.ConditionFalse
			}
		}
	}
	return out
}

func vmCommand(name string, cmd []string, tty, stdin bool) []string {
	if cmd == nil {
		return []string{"podman", "attach", "--sig-proxy=false", name}
	}
	argv := []string{"podman", "exec"}
	if stdin {
		argv = append(argv, "-i")
	}
	if tty {
		argv = append(argv, "-t")
	}
	return append(append(argv, name), cmd...)
}
