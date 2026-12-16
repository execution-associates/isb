package main

import (
	"context"
	"time"

	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
)

// NotifyPods replaces VK's five-second synchronous adapter. Publish the
// pod_apply result immediately. One periodic list covers subsequent changes
// to probes, IPs and process state for all admitted pods.
func (p *provider) NotifyPods(ctx context.Context, notify func(*v1.Pod)) {
	p.notify = notify
	go func() {
		tick := time.NewTicker(5 * time.Second)
		defer tick.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-tick.C:
				p.syncStatuses(ctx)
			}
		}
	}()
}

func (p *provider) syncStatuses(ctx context.Context) {
	// A list can overlap a delete or another apply. Match both the UID and
	// snapshot pointer so that a delayed reply cannot undo either operation.
	before := map[types.NamespacedName]*v1.Pod{}
	p.applied.Range(func(k, v any) bool {
		pod := v.(*v1.Pod)
		if !p.replaced(k.(types.NamespacedName), pod) && pod.Status.Phase != v1.PodFailed && pod.Status.Phase != v1.PodSucceeded {
			before[k.(types.NamespacedName)] = pod
		}
		return true
	})
	if len(before) == 0 {
		return
	}
	rows, err := p.list(ctx, "", "")
	if err != nil {
		return
	}
	for _, row := range rows {
		key := types.NamespacedName{Namespace: row.Namespace, Name: row.Name}
		pod := before[key]
		if pod == nil || row.UID != pod.UID || row.Instance == "" {
			continue
		}
		delete(before, key)
		next := pod.DeepCopy()
		next.Status = row.podStatus(pod)
		p.publish(key, pod, next)
	}
	for key, pod := range before {
		if pod.Status.Phase == v1.PodRunning || time.Since(pod.CreationTimestamp.Time) > time.Minute {
			next := terminated(pod)
			next.Status.Phase = v1.PodFailed
			next.Status.Reason = "PodNotFound"
			for i := range next.Status.ContainerStatuses {
				t := next.Status.ContainerStatuses[i].State.Terminated
				t.ExitCode, t.Reason = 137, "ContainerNotFound"
			}
			p.publish(key, pod, next)
		}
	}
}

func (p *provider) publish(key types.NamespacedName, pod, next *v1.Pod) {
	defer p.volumes.lock(key)()
	if p.applied.CompareAndSwap(key, pod, next) {
		if p.volumes.queue != nil && p.advanceInit(key) {
			p.volumes.queue.Add(key)
		}
		p.notify(next.DeepCopy())
	}
}

func terminated(pod *v1.Pod) *v1.Pod {
	out := pod.DeepCopy()
	out.Status.Phase = v1.PodSucceeded
	out.Status.Reason = "ProviderDeleted"
	for i := range out.Status.ContainerStatuses {
		cs := &out.Status.ContainerStatuses[i]
		cs.Ready = false
		if cs.State.Terminated != nil {
			continue
		}
		t := &v1.ContainerStateTerminated{Reason: out.Status.Reason, FinishedAt: metav1.Now()}
		if cs.State.Running != nil {
			t.StartedAt = cs.State.Running.StartedAt
		}
		cs.State = v1.ContainerState{Terminated: t}
	}
	for i := range out.Status.Conditions {
		c := &out.Status.Conditions[i]
		if c.Type == v1.ContainersReady || c.Type == v1.PodReady {
			c.Status = v1.ConditionFalse
			c.LastTransitionTime = metav1.Now()
		}
	}
	return out
}
