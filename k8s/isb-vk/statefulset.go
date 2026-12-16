package main

import (
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/types"
)

// VK compares mutable fields without the UID. A rapid force-delete and
// recreate can appear as a single informer update with identical fields.
// In that case VK can skip enqueueing the new pod altogether. Use the
// existing refresh queue to reconcile it under the per-name lock.
func (p *provider) replacement(pod *v1.Pod) *v1.Pod {
	if p.pods == nil {
		return nil
	}
	current, err := p.pods.Pods(pod.Namespace).Get(pod.Name)
	if err != nil || current.UID == pod.UID {
		return nil
	}
	return current
}

func (p *provider) replaced(key types.NamespacedName, pod *v1.Pod) bool {
	if p.replacement(pod) == nil {
		return false
	}
	if p.volumes.queue != nil {
		p.volumes.queue.Add(key)
	}
	return true
}
