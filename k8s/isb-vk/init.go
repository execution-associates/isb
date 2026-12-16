package main

import (
	"context"
	"fmt"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/types"
)

type initSpec struct {
	Sidecar bool   `json:"sidecar,omitempty"`
	Name    string `json:"name"`
	Spec    spec   `json:"spec"`
}

// Use the same translation, env resolution and projection code for each
// stage. The pod identity stays intact for downward API and TokenRequest.
func stagePod(pod *v1.Pod, i int) *v1.Pod {
	view := *pod
	view.Spec.Containers = []v1.Container{pod.Spec.InitContainers[i]}
	view.Spec.InitContainers = nil
	return &view
}

func (services *services) withInit(pod *v1.Pod, s spec) (spec, error) {
	names := map[string]bool{pod.Spec.Containers[0].Name: true}
	for i, c := range pod.Spec.InitContainers {
		if names[c.Name] || c.Name == "" || c.RestartPolicy != nil || len(c.RestartPolicyRules) > 0 {
			return spec{}, fmt.Errorf("unsupported init container name or restart policy for %q", c.Name)
		}
		names[c.Name] = true
		stage, err := services.translate(stagePod(pod, i))
		if err != nil {
			return spec{}, fmt.Errorf("init container %q: %w", c.Name, err)
		}
		if stage.Restart == "always" {
			stage.Restart = "on-failure"
		}
		s.Init = append(s.Init, initSpec{Name: c.Name, Spec: stage})
	}
	return s, nil
}

func (src sources) resolveInit(pod *v1.Pod, s *spec) error {
	for i := range s.Init {
		stage := &s.Init[i].Spec
		if err := src.resolveEnv(stagePod(pod, i), stage.Env); err != nil {
			return err
		}
		stage.Entrypoint = expandArgs(stage.Entrypoint, stage.Env)
		stage.Command = expandArgs(stage.Command, stage.Env)
	}
	return nil
}

func sharedEmptyDir(pod *v1.Pod, name string) bool {
	for _, c := range pod.Spec.InitContainers {
		for _, m := range c.VolumeMounts {
			if m.Name == name {
				return true
			}
		}
	}
	return false
}

func (v *projection) renderInit(ctx context.Context, s *spec) error {
	for i := range s.Init {
		stage := *v
		stage.pod = stagePod(v.pod, i)
		// Include init mounts when deciding which emptyDirs need backing disks.
		stage.pod.Spec.InitContainers = v.pod.Spec.InitContainers
		if err := stage.render(ctx, &s.Init[i].Spec); err != nil {
			return err
		}
	}
	return nil
}

func (r status) withInitStatus(pod *v1.Pod) v1.PodStatus {
	app := r
	if r.Initializing {
		app = status{Phase: v1.PodPending, Message: "PodInitializing", StartedAt: r.StartedAt}
	}
	s := app.appStatus(pod)
	if r.Initializing {
		s.Phase = r.Phase
		s.ContainerStatuses[0].ContainerID = ""
		s.ContainerStatuses[0].State.Waiting.Reason = "PodInitializing"
		for i := range s.Conditions {
			if s.Conditions[i].Type == v1.PodInitialized {
				s.Conditions[i].Status = v1.ConditionFalse
				s.Conditions[i].Reason = "ContainersNotInitialized"
			}
		}
	}
	for i, c := range pod.Spec.InitContainers {
		cs := v1.ContainerStatus{Name: c.Name, Image: c.Image, State: v1.ContainerState{Waiting: &v1.ContainerStateWaiting{Reason: "PodInitializing"}}}
		if i < len(r.Init) && r.Init[i].Name == c.Name {
			row := r.Init[i]
			cs = row.appStatus(stagePod(pod, i)).ContainerStatuses[0]
			cs.Ready = row.Phase == v1.PodSucceeded
		}
		s.InitContainerStatuses = append(s.InitContainerStatuses, cs)
	}
	return s
}

func (r status) containerInstance(pod *v1.Pod, name string) (string, error) {
	if podVM(pod) {
		for _, row := range r.Containers {
			if row.Name == name {
				return r.Instance, nil
			}
		}
	} else if !r.Initializing && len(pod.Spec.Containers) == 1 && name == pod.Spec.Containers[0].Name {
		return r.Instance, nil
	}
	for _, row := range r.Init {
		if row.Name == name {
			return row.Instance, nil
		}
	}
	return "", errdefs.NotFoundf("container %q not found", name)
}

// Only the serialized refresh worker advances a completed stage. A failed
// apply is retried by the same queue, including after a lost HTTP reply.
func (p *provider) advanceInit(key types.NamespacedName) bool {
	value, ok := p.applied.Load(key)
	if !ok {
		return false
	}
	s := value.(*v1.Pod).Status
	if s.Phase != v1.PodPending || len(s.ContainerStatuses) != 1 || s.ContainerStatuses[0].ContainerID != "" {
		return false
	}
	for _, cs := range s.InitContainerStatuses {
		if cs.State.Running != nil || cs.State.Terminated != nil && cs.State.Terminated.ExitCode != 0 {
			return false
		}
		if cs.State.Waiting != nil {
			return cs.ContainerID == ""
		}
	}
	return len(s.InitContainerStatuses) > 0
}

func (p *provider) updateInit(key types.NamespacedName, next *v1.Pod) {
	old, ok := p.applied.Load(key)
	if ok && old.(*v1.Pod).UID == next.UID && p.applied.CompareAndSwap(key, old, next) && p.notify != nil {
		p.notify(next.DeepCopy())
	}
}
