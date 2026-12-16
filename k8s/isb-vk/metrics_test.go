package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/prometheus/common/expfmt"
	"github.com/prometheus/common/model"
	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	"k8s.io/apimachinery/pkg/types"
	stats "k8s.io/kubelet/pkg/apis/stats/v1alpha1"
)

func TestMetricsRoutes(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "POST" || r.URL.Path != "/pod_metrics" {
			t.Errorf("unexpected call %s %s", r.Method, r.URL.Path)
		}
		calls.Add(1)
		fmt.Fprint(w, `{"result":{"timestamp_ms":1767225620123,"pods":[{"name":"web","namespace":"team","uid":"abc","cpu_ns":1250000000,"memory_bytes":4096,"started_at":1767225600}]}}`)
	}))
	defer server.Close()
	p := &provider{client: client{tools: server.URL + "/"}}
	pod := examplePod()
	key := types.NamespacedName{Namespace: pod.Namespace, Name: pod.Name}
	p.applied.Store(key, pod)
	h := api.PodHandler(api.PodHandlerConfig{GetStatsSummary: p.GetStatsSummary, GetMetricsResource: p.GetMetricsResource}, true)
	get := func(path string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		h.ServeHTTP(w, httptest.NewRequest("GET", path, nil))
		if w.Code != 200 {
			t.Fatalf("%s: %d %s", path, w.Code, w.Body)
		}
		return w
	}
	var s stats.Summary
	if err := json.NewDecoder(get("/stats/summary").Body).Decode(&s); err != nil {
		t.Fatal(err)
	}
	if s.Node.NodeName != "isb" || *s.Node.CPU.UsageCoreNanoSeconds != 1250000000 || *s.Node.Memory.WorkingSetBytes != 4096 || len(s.Pods) != 1 {
		t.Fatalf("bad summary %+v", s)
	}
	row := s.Pods[0]
	if row.PodRef.UID != "abc" || row.StartTime.Unix() != 1767225600 || *row.Memory.UsageBytes != 4096 || len(row.Containers) != 1 || row.Containers[0].Name != "app" || *row.Containers[0].CPU.UsageCoreNanoSeconds != 1250000000 || row.CPU.Time.Unix() != 1767225620 {
		t.Fatalf("bad pod %+v", row)
	}
	parser := expfmt.NewTextParser(model.LegacyValidation)
	families, err := parser.TextToMetricFamilies(get("/metrics/resource").Body)
	if err != nil {
		t.Fatal(err)
	}
	for _, scope := range []string{"node", "pod", "container"} {
		cpu := families[scope+"_cpu_usage_seconds_total"].GetMetric()
		mem := families[scope+"_memory_working_set_bytes"].GetMetric()
		if len(cpu) != 1 || len(mem) != 1 || cpu[0].GetCounter().GetValue() != 1.25 || mem[0].GetGauge().GetValue() != 4096 || cpu[0].GetTimestampMs() != 1767225620123 || mem[0].GetTimestampMs() != 1767225620123 {
			t.Fatalf("%s cpu %v mem %v", scope, cpu, mem)
		}
		if scope == "container" {
			labels := map[string]string{}
			for _, l := range cpu[0].Label {
				labels[l.GetName()] = l.GetValue()
			}
			if labels["namespace"] != "team" || labels["pod"] != "web" || labels["container"] != "app" {
				t.Fatalf("bad labels %v", labels)
			}
		}
	}
	starts := families["container_start_time_seconds"].GetMetric()
	if len(starts) != 1 || starts[0].GetGauge().GetValue() != 1767225600 || calls.Load() != 2 {
		t.Fatalf("start %v calls %d", starts, calls.Load())
	}
	replacement := pod.DeepCopy()
	replacement.UID = "new"
	p.applied.Store(key, replacement)
	summary, err := p.GetStatsSummary(t.Context())
	if err != nil || len(summary.Pods) != 0 {
		t.Fatalf("stale UID %+v %v", summary, err)
	}
}

func TestNodeCPUCounter(t *testing.T) {
	snapshots := []string{
		`[{"uid":"a","cpu_ns":10,"memory_bytes":4},{"uid":"b","cpu_ns":20,"memory_bytes":5}]`,
		`[{"uid":"a","cpu_ns":15,"memory_bytes":4}]`,
		`[{"uid":"a","cpu_ns":2,"memory_bytes":3}]`,
		`[]`,
	}
	var n atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		i := n.Add(1) - 1
		fmt.Fprintf(w, `{"result":{"timestamp_ms":%d,"pods":%s}}`, 1000+i, snapshots[i])
	}))
	defer server.Close()
	p := &provider{client: client{tools: server.URL + "/"}}
	for i, want := range []uint64{30, 35, 37, 37} {
		s, err := p.GetStatsSummary(t.Context())
		if err != nil || *s.Node.CPU.UsageCoreNanoSeconds != want || *s.Node.Memory.WorkingSetBytes != []uint64{9, 4, 3, 0}[i] {
			t.Fatalf("sample %d %+v %v", i, s, err)
		}
	}
}
