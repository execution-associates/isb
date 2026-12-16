package main

import (
	"encoding/json"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/resource"
	"k8s.io/apimachinery/pkg/util/intstr"
	"strings"
	"testing"
)

func TestProbeSpec(t *testing.T) {
	pod := examplePod()
	c := &pod.Spec.Containers[0]
	c.Ports = []v1.ContainerPort{{Name: "web", ContainerPort: 8080}}
	c.StartupProbe = &v1.Probe{ProbeHandler: v1.ProbeHandler{Exec: &v1.ExecAction{Command: []string{"/check", "a b"}}}}
	c.ReadinessProbe = &v1.Probe{ProbeHandler: v1.ProbeHandler{HTTPGet: &v1.HTTPGetAction{Port: intstr.FromString("web"), Path: "/ready"}}, InitialDelaySeconds: 2, PeriodSeconds: 3, TimeoutSeconds: 4, FailureThreshold: 5, SuccessThreshold: 6}
	c.LivenessProbe = &v1.Probe{ProbeHandler: v1.ProbeHandler{TCPSocket: &v1.TCPSocketAction{Port: intstr.FromInt32(4321)}}}
	c.Resources.Requests = v1.ResourceList{v1.ResourceCPU: resource.MustParse("200m"), v1.ResourceMemory: resource.MustParse("1Mi")}
	c.Resources.Limits = v1.ResourceList{v1.ResourceCPU: resource.MustParse("2")}
	s, err := (&services{}).translate(pod)
	if err != nil {
		t.Fatal(err)
	}
	b, _ := json.Marshal(s)
	for _, want := range []string{`"startup":{"exec":["/check","a b"]}`, `"liveness":{"tcp_socket":4321}`, `"readiness":{"http_get":{"port":8080,"path":"/ready"},"initial_delay_seconds":2,"period_seconds":3,"timeout_seconds":4,"failure_threshold":5,"success_threshold":6}`, `"cpus":"2"`, `"mem_limit":"1048576"`} {
		if !strings.Contains(string(b), want) {
			t.Errorf("%s missing %s", b, want)
		}
	}
	for _, ready := range []bool{false, true} {
		st := status{Phase: v1.PodRunning, Ready: ready}.podStatus(pod)
		found := false
		for _, cond := range st.Conditions {
			if cond.Type == v1.PodReady {
				found = true
				if (cond.Status == v1.ConditionTrue) != ready {
					t.Error(cond)
				}
			}
		}
		if !found || st.ContainerStatuses[0].Ready != ready {
			t.Fatal(st)
		}
	}
}
func TestProbeErrors(t *testing.T) {
	for _, p := range []v1.ProbeHandler{{GRPC: &v1.GRPCAction{}}, {Exec: &v1.ExecAction{}}, {HTTPGet: &v1.HTTPGetAction{Port: intstr.FromString("missing")}}, {TCPSocket: &v1.TCPSocketAction{Host: "elsewhere", Port: intstr.FromInt32(80)}}} {
		if _, err := translateProbe(&v1.Probe{ProbeHandler: p}, nil, false); err == nil {
			t.Errorf("accepted %+v", p)
		}
	}
	pod := examplePod()
	pod.Spec.Containers[0].Resources.Requests = v1.ResourceList{v1.ResourceEphemeralStorage: resource.MustParse("1Gi")}
	if _, err := (&services{}).translate(pod); err == nil || !strings.Contains(err.Error(), "ephemeral-storage") {
		t.Fatal(err)
	}
}

func TestUnsupportedPodResources(t *testing.T) {
	pod := examplePod()
	pod.Spec.Resources = &v1.ResourceRequirements{Limits: v1.ResourceList{v1.ResourceCPU: resource.MustParse("3")}}
	if _, err := (&services{}).translate(pod); err == nil || !strings.Contains(err.Error(), "pod-level resources") {
		t.Fatal(err)
	}
}

func TestProbeTerminationGrace(t *testing.T) {
	grace := int64(5)
	p := &v1.Probe{ProbeHandler: v1.ProbeHandler{TCPSocket: &v1.TCPSocketAction{Port: intstr.FromInt32(8000)}}, TerminationGracePeriodSeconds: &grace}
	got, err := translateProbe(p, nil, false)
	if err != nil || got.Grace != 5 {
		t.Fatalf("liveness grace: %+v, %v", got, err)
	}
	if _, err := translateProbe(p, nil, true); err == nil {
		t.Fatal("accepted readiness grace")
	}
	grace = 0
	if _, err := translateProbe(p, nil, false); err == nil {
		t.Fatal("accepted zero grace")
	}
}
