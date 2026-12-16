package main

import (
	"context"
	"sync"
	"time"

	dto "github.com/prometheus/client_model/go"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	stats "k8s.io/kubelet/pkg/apis/stats/v1alpha1"
)

type podSample struct {
	Name, Namespace string
	UID             types.UID
	StartedAt       int64  `json:"started_at"`
	CPU             uint64 `json:"cpu_ns"`
	Memory          uint64 `json:"memory_bytes"`
}

// Keep CPU consumed by deleted pods in the node counter. Serialize scrapes
// across the two routes so older samples cannot arrive after newer ones.
type nodeMetrics struct {
	mu       sync.Mutex
	started  metav1.Time
	cpu      uint64
	previous map[types.UID]podSample
}

func (p *provider) GetStatsSummary(ctx context.Context) (*stats.Summary, error) {
	m := &p.metrics
	m.mu.Lock()
	defer m.mu.Unlock()
	var snapshot struct {
		Timestamp int64 `json:"timestamp_ms"`
		Pods      []podSample
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if err := p.call(ctx, "pod_metrics", struct{}{}, &snapshot); err != nil {
		return nil, err
	}
	at := metav1.NewTime(time.UnixMilli(snapshot.Timestamp))
	if m.started.IsZero() {
		m.started = at
	}
	summary := &stats.Summary{Node: stats.NodeStats{NodeName: "isb", StartTime: m.started}, Pods: make([]stats.PodStats, 0, len(snapshot.Pods))}
	current := make(map[types.UID]podSample, len(snapshot.Pods))
	var memory uint64
	for _, row := range snapshot.Pods {
		delta := row.CPU
		if prev, ok := m.previous[row.UID]; ok && prev.StartedAt == row.StartedAt && prev.CPU <= row.CPU {
			delta -= prev.CPU
		}
		m.cpu += delta
		memory += row.Memory
		current[row.UID] = row
		// GetPod only reads the local cache. A name may already have been reused.
		pod, err := p.GetPod(ctx, row.Namespace, row.Name)
		if err != nil || pod.UID != row.UID {
			continue
		}
		started := metav1.NewTime(time.Unix(row.StartedAt, 0))
		cpu := &stats.CPUStats{Time: at, UsageCoreNanoSeconds: &row.CPU}
		mem := &stats.MemoryStats{Time: at, UsageBytes: &row.Memory, WorkingSetBytes: &row.Memory}
		var containers []stats.ContainerStats
		if !podVM(pod) && len(pod.Spec.Containers) == 1 {
			containers = []stats.ContainerStats{{Name: pod.Spec.Containers[0].Name, StartTime: started, CPU: cpu, Memory: mem}}
		}
		summary.Pods = append(summary.Pods, stats.PodStats{
			PodRef: stats.PodReference{Name: row.Name, Namespace: row.Namespace, UID: string(row.UID)}, StartTime: started,
			CPU: cpu, Memory: mem, Containers: containers,
		})
	}
	m.previous = current
	total := m.cpu
	summary.Node.CPU = &stats.CPUStats{Time: at, UsageCoreNanoSeconds: &total}
	summary.Node.Memory = &stats.MemoryStats{Time: at, UsageBytes: &memory, WorkingSetBytes: &memory}
	return summary, nil
}

func (p *provider) GetMetricsResource(ctx context.Context) ([]*dto.MetricFamily, error) {
	summary, err := p.GetStatsSummary(ctx)
	if err != nil {
		return nil, err
	}
	at := summary.Node.CPU.Time.UnixMilli()
	var families []*dto.MetricFamily
	byName := map[string]*dto.MetricFamily{}
	add := func(name string, kind dto.MetricType, value float64, labels []*dto.LabelPair) {
		f := byName[name]
		if f == nil {
			f = &dto.MetricFamily{Name: &name, Type: &kind}
			byName[name] = f
			families = append(families, f)
		}
		sample := &dto.Metric{Label: labels, TimestampMs: &at}
		if kind == dto.MetricType_COUNTER {
			sample.Counter = &dto.Counter{Value: &value}
		} else {
			sample.Gauge = &dto.Gauge{Value: &value}
		}
		f.Metric = append(f.Metric, sample)
	}
	usage := func(scope string, cpu *stats.CPUStats, mem *stats.MemoryStats, labels []*dto.LabelPair) {
		add(scope+"_cpu_usage_seconds_total", dto.MetricType_COUNTER, float64(*cpu.UsageCoreNanoSeconds)/1e9, labels)
		add(scope+"_memory_working_set_bytes", dto.MetricType_GAUGE, float64(*mem.WorkingSetBytes), labels)
	}
	label := func(name, value string) *dto.LabelPair { return &dto.LabelPair{Name: &name, Value: &value} }
	usage("node", summary.Node.CPU, summary.Node.Memory, nil)
	for _, pod := range summary.Pods {
		labels := []*dto.LabelPair{label("namespace", pod.PodRef.Namespace), label("pod", pod.PodRef.Name)}
		usage("pod", pod.CPU, pod.Memory, labels)
		for _, c := range pod.Containers {
			set := append(labels, label("container", c.Name))
			usage("container", c.CPU, c.Memory, set)
			add("container_start_time_seconds", dto.MetricType_GAUGE, float64(c.StartTime.Unix()), set)
		}
	}
	return families, nil
}
