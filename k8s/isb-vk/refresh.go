package main

import (
	"context"
	"errors"
	"net/http"
	"reflect"
	"regexp"
	"slices"
	"sync"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/node"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/tools/cache"
	"k8s.io/client-go/util/workqueue"
	"k8s.io/utils/keymutex"
)

// Informers only enqueue work. Serialize each refresh with pod updates and
// deletion so a delayed token renewal cannot recreate a deleted instance.
type volumeManager struct {
	sources
	synced []cache.InformerSynced
	locks  keymutex.KeyMutex
	queue  workqueue.TypedRateLimitingInterface[types.NamespacedName]
	active sync.Map // NamespacedName -> *mountedPod
}

type mountedPod struct {
	projection
	current spec // freeze process environment while updating files
}

func (p *provider) watchVolumes(ctx context.Context, cfg *node.PodControllerConfig) error {
	m := &p.volumes
	m.configs = cfg.ConfigMapInformer.Lister()
	m.secrets = cfg.SecretInformer.Lister()
	m.locks = keymutex.NewHashed(256)
	m.queue = workqueue.NewTypedRateLimitingQueue(workqueue.DefaultTypedControllerRateLimiter[types.NamespacedName]())
	context.AfterFunc(ctx, m.queue.ShutDown)
	for secret, informer := range map[bool]cache.SharedIndexInformer{false: cfg.ConfigMapInformer.Informer(), true: cfg.SecretInformer.Informer()} {
		m.synced = append(m.synced, informer.HasSynced)
		changed := func(obj any) {
			key, err := cache.DeletionHandlingMetaNamespaceKeyFunc(obj)
			if err != nil {
				return
			}
			ns, name, err := cache.SplitMetaNamespaceKey(key)
			if err != nil {
				return
			}
			m.active.Range(func(k, value any) bool {
				pod := value.(*mountedPod).pod
				if pod.Namespace == ns && references(pod, secret, name) {
					m.queue.Add(k.(types.NamespacedName))
				}
				return true
			})
		}
		if _, err := informer.AddEventHandler(cache.ResourceEventHandlerFuncs{AddFunc: changed, DeleteFunc: changed, UpdateFunc: func(_, obj any) { changed(obj) }}); err != nil {
			return err
		}
	}
	go func() {
		for {
			key, done := m.queue.Get()
			if done {
				return
			}
			if err := p.refresh(ctx, key); err != nil {
				m.queue.AddRateLimited(key)
			} else {
				m.queue.Forget(key)
			}
			m.queue.Done(key)
		}
	}()
	return nil
}

func references(p *v1.Pod, secret bool, name string) bool {
	for _, vol := range p.Spec.Volumes {
		list, _, _ := projected(vol)
		for _, r := range list {
			if secret && r.Secret != nil && r.Secret.Name == name || !secret && r.ConfigMap != nil && r.ConfigMap.Name == name {
				return true
			}
		}
	}
	return false
}

func (m *volumeManager) lock(key types.NamespacedName) func() {
	if m.locks == nil {
		return func() {}
	}
	m.locks.LockKey(key.String())
	return func() { _ = m.locks.UnlockKey(key.String()) }
}

func applyClient(s spec) *http.Client {
	if len(s.Containers) == 0 {
		return httpClient
	}
	// Allow the daemon its 15-minute nested VM readiness window plus image and file transfer.
	return &http.Client{Timeout: 18 * time.Minute, CheckRedirect: httpClient.CheckRedirect, Transport: httpClient.Transport}
}

func (p *provider) applySpec(ctx context.Context, pod *v1.Pod, s spec) error {
	args := map[string]any{"name": pod.Name, "namespace": pod.Namespace, "uid": pod.UID, "spec": s}
	var result struct{ Pods []status }
	err := p.callWithClient(ctx, applyClient(s), "pod_apply", args, &result)
	if err == nil {
		for _, row := range result.Pods {
			if row.Namespace == pod.Namespace && row.Name == pod.Name && row.UID == pod.UID && row.Instance != "" {
				pod.Status = row.podStatus(pod)
				break
			}
		}
	}
	if err != nil && (len(s.Containers) > 0 || len(s.Init) > 0 || len(s.Files) > 0 || len(s.Env) > 0) {
		return errors.New("pod_apply failed for pod with files or environment")
	}
	return err
}

func (p *provider) mount(ctx context.Context, key types.NamespacedName, pod *v1.Pod, s spec) error {
	m := &p.volumes
	// VK starts the pod and source informers concurrently. An unsynced
	// cache could permanently omit optional values from the environment.
	c := pod.Spec.Containers[0]
	if (len(s.Containers) > 0 || len(s.Init) > 0 || len(c.EnvFrom) > 0 || len(c.Env) > 0 || len(c.VolumeMounts) > 0) && !cache.WaitForCacheSync(ctx.Done(), m.synced...) {
		return ctx.Err()
	}
	if len(s.Containers) > 0 {
		if err := m.resolveMulti(pod, &s); err != nil {
			return err
		}
	} else {
		if err := m.resolveEnv(pod, s.Env); err != nil {
			return err
		}
		s.Entrypoint = expandArgs(s.Entrypoint, s.Env)
		s.Command = expandArgs(s.Command, s.Env)
		if err := m.resolveInit(pod, &s); err != nil {
			return err
		}
		if len(s.Init) == 0 && len(pod.Spec.Containers[0].VolumeMounts) == 0 {
			if err := p.applySpec(ctx, pod, s); err != nil {
				return err
			}
			m.active.Delete(key)
			return nil
		}
	}
	state := &mountedPod{projection: projection{sources: m.sources, pod: pod.DeepCopy(), tokens: map[tokenKey]token{}}}
	if err := state.render(ctx, &s); err != nil {
		return err
	}
	if err := p.applySpec(ctx, pod, s); err != nil {
		return err
	}
	state.current = s
	m.active.Store(key, state)
	// Close the race with a source edit during the initial image pull.
	if m.queue != nil {
		m.queue.Add(key)
	}
	return nil
}

func (p *provider) refresh(ctx context.Context, key types.NamespacedName) error {
	m := &p.volumes
	defer m.lock(key)()
	if old, ok := p.applied.Load(key); ok {
		if next := p.replacement(old.(*v1.Pod)); next != nil {
			if next.DeletionTimestamp != nil || next.Status.Phase == v1.PodFailed || next.Status.Phase == v1.PodSucceeded {
				return nil
			}
			return p.createLocked(ctx, key, next)
		}
	}
	value, ok := m.active.Load(key)
	if !ok {
		return nil
	}
	state := value.(*mountedPod)
	next := state.current
	next.Init = slices.Clone(next.Init)
	next.Containers = slices.Clone(next.Containers)
	if err := state.render(ctx, &next); err != nil {
		return err
	}
	if !reflect.DeepEqual(next, state.current) || p.advanceInit(key) {
		copy := state.pod.DeepCopy()
		if err := p.applySpec(ctx, copy, next); err != nil {
			return err
		}
		state.current = next
		if len(next.Init) > 0 {
			p.updateInit(key, copy)
		}
	}
	for _, t := range state.tokens {
		m.queue.AddAfter(key, time.Until(t.refresh))
	}
	return nil
}

var argumentRef = regexp.MustCompile(`\$\$|\$\([^)]*\)`)

// Kubernetes expands command and args after resolving the container environment.
// Keep unknown references literal and never expand a replacement a second time.
func expandArgs(args []string, env map[string]string) []string {
	out := slices.Clone(args)
	for i, arg := range args {
		out[i] = argumentRef.ReplaceAllStringFunc(arg, func(ref string) string {
			if ref == "$$" {
				return "$"
			}
			if value, ok := env[ref[2:len(ref)-1]]; ok {
				return value
			}
			return ref
		})
	}
	return out
}
