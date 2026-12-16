package main

import (
	"context"
	"sync"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	corelisters "k8s.io/client-go/listers/core/v1"
	"k8s.io/client-go/tools/record"
)

type provider struct {
	pods     corelisters.PodLister
	metrics  nodeMetrics
	services services
	client
	events record.EventRecorder
	notify func(*v1.Pod)
	// pod_status omits the original spec. Keep immutable snapshots for VK's
	// update comparisons. On restart VK replays pod_apply idempotently.
	applied  sync.Map // types.NamespacedName -> *v1.Pod
	volumes  volumeManager
	creating sync.Map // types.NamespacedName -> *v1.Pod while pod_apply is in flight
}

func (p *provider) CreatePod(ctx context.Context, pod *v1.Pod) error {
	key := types.NamespacedName{Namespace: pod.Namespace, Name: pod.Name}
	defer p.volumes.lock(key)()
	return p.createLocked(ctx, key, pod)
}

func (p *provider) createLocked(ctx context.Context, key types.NamespacedName, pod *v1.Pod) error {
	if p.replacement(pod) != nil {
		return nil
	}
	copy := pod.DeepCopy()
	// Expose Pending during a cold pull but keep the spec out of GetPod
	// until apply succeeds, so a failed apply is retried.
	p.creating.Store(key, copy)
	defer p.creating.CompareAndDelete(key, copy)
	s, err := p.services.translate(pod)
	if err != nil {
		p.volumes.active.Delete(key)
		copy.Status = v1.PodStatus{Phase: v1.PodFailed, Reason: "UnsupportedPod", Message: err.Error()}
		p.events.Event(pod, v1.EventTypeWarning, copy.Status.Reason, copy.Status.Message)
	} else {
		if err = p.mount(ctx, key, copy, s); err != nil {
			return err
		}
	}
	p.applied.Store(key, copy)
	if p.notify != nil {
		p.notify(copy.DeepCopy())
	}
	return nil
}

func (p *provider) UpdatePod(ctx context.Context, pod *v1.Pod) error { return p.CreatePod(ctx, pod) }

func (p *provider) GetPod(_ context.Context, ns, name string) (*v1.Pod, error) {
	snapshot, ok := p.applied.Load(types.NamespacedName{Namespace: ns, Name: name})
	if !ok || p.replacement(snapshot.(*v1.Pod)) != nil {
		return nil, errdefs.NotFoundf("pod %s/%s not found", ns, name)
	}
	return snapshot.(*v1.Pod).DeepCopy(), nil
}

// Include instances left behind during downtime for VK's startup cleanup.
func (p *provider) GetPods(ctx context.Context) ([]*v1.Pod, error) {
	rows, err := p.list(ctx, "", "")
	if err != nil {
		return nil, err
	}
	pods := make([]*v1.Pod, 0, len(rows))
	for _, r := range rows {
		pod, err := p.GetPod(ctx, r.Namespace, r.Name)
		if err != nil || pod.UID != r.UID {
			pod = &v1.Pod{ObjectMeta: metav1.ObjectMeta{Name: r.Name, Namespace: r.Namespace, UID: r.UID}}
		}
		pod.Status = r.podStatus(pod)
		pods = append(pods, pod)
	}
	return pods, nil
}

func (p *provider) DeletePod(ctx context.Context, pod *v1.Pod) error {
	key := types.NamespacedName{Namespace: pod.Namespace, Name: pod.Name}
	defer p.volumes.lock(key)()
	snapshot, ok := p.applied.Load(key)
	if ok && snapshot.(*v1.Pod).UID != pod.UID {
		return nil
	}
	p.volumes.active.Delete(key)
	// Use the exact instance name
	// returned for this UID, including any truncation and hash applied by isb.
	row, err := p.lookup(ctx, pod)
	if err != nil && !errdefs.IsNotFound(err) {
		return err
	}
	if err == nil {
		grace := int64(30)
		if pod.Spec.TerminationGracePeriodSeconds != nil {
			grace = *pod.Spec.TerminationGracePeriodSeconds
		}
		if pod.DeletionGracePeriodSeconds != nil {
			grace = *pod.DeletionGracePeriodSeconds
		}
		if err = p.call(ctx, "pod_delete", map[string]any{"name": row.Instance, "uid": pod.UID, "grace_seconds": grace}, nil); err != nil {
			return err
		}
	}
	if ok {
		for {
			current, exists := p.applied.Load(key)
			if !exists || current.(*v1.Pod).UID != pod.UID || p.applied.CompareAndDelete(key, current) {
				break
			}
		}
	}
	if p.notify != nil && pod.Status.Phase != v1.PodSucceeded && pod.Status.Phase != v1.PodFailed {
		p.notify(terminated(pod))
	}
	return nil
}

// GetPodStatus also supports direct synchronous queries.
func (p *provider) GetPodStatus(ctx context.Context, ns, name string) (*v1.PodStatus, error) {
	key := types.NamespacedName{Namespace: ns, Name: name}
	_, creating := p.creating.Load(key)
	snapshot, ok := p.applied.Load(key)
	if !ok {
		if creating {
			return &v1.PodStatus{Phase: v1.PodPending}, nil
		}
		return nil, errdefs.NotFoundf("pod %s/%s not found", ns, name)
	}
	pod := snapshot.(*v1.Pod)
	if pod.Status.Reason == "UnsupportedPod" {
		return pod.Status.DeepCopy(), nil
	}
	row, err := p.lookup(ctx, pod)
	if err != nil {
		return nil, err
	}
	current := row.podStatus(pod)
	// Publish fresh status without replacing a concurrent apply or delete.
	next := pod.DeepCopy()
	next.Status = *current.DeepCopy()
	p.applied.CompareAndSwap(key, snapshot, next)
	return &current, nil
}

func (r status) podStatus(pod *v1.Pod) v1.PodStatus {
	if podVM(pod) {
		return r.multiStatus(pod)
	}
	if len(pod.Spec.Containers) == 1 && len(pod.Spec.InitContainers) > 0 {
		return r.withInitStatus(pod)
	}
	return r.appStatus(pod)
}

func (r status) appStatus(pod *v1.Pod) v1.PodStatus {
	s := v1.PodStatus{Phase: r.Phase, Message: r.Message, PodIP: r.IP}
	if r.IP != "" {
		s.PodIPs = []v1.PodIP{{IP: r.IP}}
	}
	var start metav1.Time
	if r.StartedAt > 0 {
		start = metav1.NewTime(time.Unix(r.StartedAt, 0))
		s.StartTime = &start
	}
	ready := r.Ready && r.Phase == v1.PodRunning
	for _, kind := range []v1.PodConditionType{v1.PodScheduled, v1.PodInitialized, v1.ContainersReady, v1.PodReady} {
		condition := v1.PodCondition{Type: kind, Status: v1.ConditionTrue}
		if !ready && (kind == v1.ContainersReady || kind == v1.PodReady) {
			condition.Status = v1.ConditionFalse
			condition.Message = r.Message
		}
		condition.LastTransitionTime = metav1.Now()
		for _, previous := range pod.Status.Conditions {
			if previous.Type == kind && previous.Status == condition.Status && !previous.LastTransitionTime.IsZero() {
				condition.LastTransitionTime = previous.LastTransitionTime
			}
		}
		s.Conditions = append(s.Conditions, condition)
	}
	if len(pod.Spec.Containers) != 1 {
		return s
	}
	c := pod.Spec.Containers[0]
	cs := v1.ContainerStatus{Name: c.Name, Image: c.Image, ContainerID: "isb://" + r.Instance, Ready: ready, RestartCount: r.Restarts}
	switch r.Phase {
	case v1.PodRunning:
		cs.State.Running = &v1.ContainerStateRunning{StartedAt: start}
	case v1.PodSucceeded, v1.PodFailed:
		term := &v1.ContainerStateTerminated{StartedAt: start, ContainerID: cs.ContainerID, Reason: "Completed", Message: r.Message}
		if r.Phase == v1.PodFailed {
			term.Reason = "Error"
			term.ExitCode = 1
		}
		if r.ExitCode != nil {
			term.ExitCode = *r.ExitCode
		}
		cs.State.Terminated = term
	default:
		cs.State.Waiting = &v1.ContainerStateWaiting{Reason: string(r.Phase), Message: r.Message}
		if r.Phase == v1.PodPending && r.Message == "CrashLoopBackOff" {
			s.Phase = v1.PodRunning
			cs.State.Waiting.Reason = r.Message
		}
	}
	s.ContainerStatuses = []v1.ContainerStatus{cs}
	return s
}
