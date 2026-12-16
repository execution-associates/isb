package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	v1 "k8s.io/api/core/v1"
	networking "k8s.io/api/networking/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
	"k8s.io/client-go/tools/record"
)

func TestIngressAndLoadBalancer(t *testing.T) {
	ctx := t.Context()
	svc, _ := servicePair("team", "web", "10.0.0.3", 8123, 80)
	svc.Spec.Type = v1.ServiceTypeLoadBalancer
	path := func(typ networking.PathType, port networking.ServiceBackendPort) networking.HTTPIngressPath {
		return networking.HTTPIngressPath{Path: "/app/", PathType: &typ, Backend: networking.IngressBackend{Service: &networking.IngressServiceBackend{Name: "web", Port: port}}}
	}
	rule := networking.IngressRule{Host: "demo.example.test"}
	rule.HTTP = &networking.HTTPIngressRuleValue{Paths: []networking.HTTPIngressPath{path(networking.PathTypeExact, networking.ServiceBackendPort{Name: "http-api"}), path(networking.PathTypeImplementationSpecific, networking.ServiceBackendPort{Number: 8123})}}
	i := &networking.Ingress{ObjectMeta: metav1.ObjectMeta{Name: "app", Namespace: "team"}, Spec: networking.IngressSpec{IngressClassName: new("isb"), TLS: []networking.IngressTLS{{SecretName: "ignored"}}, Rules: []networking.IngressRule{rule}}}
	other := i.DeepCopy()
	other.Spec.IngressClassName = new("other")
	k := fake.NewSimpleClientset(svc, i)
	if err := ensureIngressClass(ctx, k); err != nil {
		t.Fatal(err)
	}
	if err := ensureIngressClass(ctx, k); err != nil {
		t.Fatal(err)
	}
	requests := make(chan exposure, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req exposure
		if r.URL.Path != "/ingress_set" || json.NewDecoder(r.Body).Decode(&req) != nil {
			t.Error("bad ingress request")
		}
		requests <- req
		w.Write([]byte(`{"result":{"ip":"127.0.0.1","errors":{}}}`))
	}))
	defer server.Close()
	events := record.NewFakeRecorder(20)
	publish := func(svcs, ings []any) exposure {
		if err := publishExposure(ctx, k, client{tools: server.URL + "/"}, events, svcs, ings); err != nil {
			t.Fatal(err)
		}
		return <-requests
	}
	req := publish([]any{svc}, []any{i, other})
	if len(req.Routes) != 2 || req.Routes[0].Type != "Exact" || req.Routes[1].Type != "Prefix" || !req.Routes[0].TLS || req.Routes[0].IP != svc.Spec.ClusterIP || req.Routes[0].Port != 8123 || len(req.Ports) != 1 || req.Ports[0].Port != 8123 {
		t.Fatalf("bad snapshot %+v", req)
	}
	if len(events.Events) == 0 || !strings.Contains(<-events.Events, "IgnoredTLSSecret") {
		t.Fatal("missing TLS warning")
	}
	got, err := k.NetworkingV1().Ingresses("team").Get(ctx, "app", metav1.GetOptions{})
	if err != nil || len(got.Status.LoadBalancer.Ingress) != 1 || got.Status.LoadBalancer.Ingress[0].Hostname != rule.Host {
		t.Fatal(got, err)
	}
	lb, err := k.CoreV1().Services("team").Get(ctx, "web", metav1.GetOptions{})
	if err != nil || len(lb.Status.LoadBalancer.Ingress) != 1 || lb.Status.LoadBalancer.Ingress[0].IP != "127.0.0.1" {
		t.Fatal(lb, err)
	}
	k.ClearActions()
	publish([]any{lb}, []any{got})
	if len(k.Actions()) != 0 {
		t.Fatal("status loop")
	}
	req = publish(nil, []any{got})
	if req.Routes == nil || req.Ports == nil || len(req.Routes)+len(req.Ports) != 0 {
		t.Fatal(req)
	}
	got, err = k.NetworkingV1().Ingresses("team").Get(ctx, "app", metav1.GetOptions{})
	if err != nil || len(got.Status.LoadBalancer.Ingress) != 0 {
		t.Fatal("stale status")
	}
}

func TestRefusedPublication(t *testing.T) {
	svc, _ := servicePair("team", "web", "10.0.0.3", 8080, 80)
	svc.Spec.Type = v1.ServiceTypeLoadBalancer
	svc.Status.LoadBalancer.Ingress = []v1.LoadBalancerIngress{{IP: "127.0.0.1"}}
	node := svc.DeepCopy()
	node.Name = "unmanaged"
	node.Spec.Type = v1.ServiceTypeNodePort
	k := fake.NewSimpleClientset(svc, node)
	events := record.NewFakeRecorder(4)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req exposure
		if json.NewDecoder(r.Body).Decode(&req) != nil || len(req.Ports) != 1 || req.Ports[0].ID != "Service/team/web" {
			t.Error("unexpected published ports")
		}
		w.Write([]byte(`{"result":{"ip":"127.0.0.1","errors":{"Service/team/web":"in use"}}}`))
	}))
	defer server.Close()
	if err := publishExposure(t.Context(), k, client{tools: server.URL + "/"}, events, []any{svc, node}, nil); err != nil {
		t.Fatal(err)
	}
	got, err := k.CoreV1().Services("team").Get(t.Context(), "web", metav1.GetOptions{})
	if err != nil || len(got.Status.LoadBalancer.Ingress) != 0 {
		t.Fatal("stale address", err)
	}
	if len(events.Events) != 2 || !strings.Contains(<-events.Events, "UnsupportedNodePort") || !strings.Contains(<-events.Events, "PublishFailed") {
		t.Fatal("missing warnings")
	}
}
