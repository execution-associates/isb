package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"
	"time"

	v1 "k8s.io/api/core/v1"
	discovery "k8s.io/api/discovery/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
)

func servicePair(ns, name, ip string, port, target int32) (*v1.Service, *discovery.EndpointSlice) {
	svc := &v1.Service{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: ns}, Spec: v1.ServiceSpec{Ports: []v1.ServicePort{{Name: "http-api", Port: port}}}}
	es := &discovery.EndpointSlice{ObjectMeta: metav1.ObjectMeta{Name: name + "-1", Namespace: ns, Labels: map[string]string{discovery.LabelServiceName: name}}, AddressType: discovery.AddressTypeIPv4, Ports: []discovery.EndpointPort{{Name: new("http-api"), Port: &target}}, Endpoints: []discovery.Endpoint{{Addresses: []string{ip}}}}
	return svc, es
}

func TestServiceRecordsAndLinks(t *testing.T) {
	api, ka := servicePair("default", "kubernetes", "10.0.0.1", 443, 6443)
	svc, es := servicePair("team", "my-db", "10.0.0.3", 80, 8080)
	es.Endpoints[0].Hostname = new("db-0")
	es.Endpoints = append(es.Endpoints, discovery.Endpoint{Addresses: []string{"10.0.0.2"}, Conditions: discovery.EndpointConditions{Ready: new(false)}})
	second := es.DeepCopy()
	second.Endpoints = []discovery.Endpoint{{Addresses: []string{"10.0.0.4", "10.0.0.3"}}}
	view := snapshot([]any{api, svc}, []any{second, es, ka})
	for name, want := range map[string][]string{"my-db.team.svc.cluster.local": {"10.0.0.3", "10.0.0.4"}, "db-0.my-db.team.svc.cluster.local": {"10.0.0.3"}, "kubernetes.default.svc.cluster.local": {"10.0.0.1"}} {
		if !slices.Equal(view.records[name], want) {
			t.Fatalf("%s: %v", name, view.records)
		}
	}
	var s services
	s.current.Store(view)
	pod := examplePod()
	env := s.env(pod)
	for key, want := range map[string]string{"KUBERNETES_SERVICE_HOST": "10.0.0.1", "KUBERNETES_SERVICE_PORT": "6443", "MY_DB_PORT": "tcp://10.0.0.3:8080", "MY_DB_PORT_80_TCP_ADDR": "10.0.0.3", "MY_DB_SERVICE_PORT_HTTP_API": "8080"} {
		if env[key] != want {
			t.Errorf("%s = %q, want %q", key, env[key], want)
		}
	}
	pod.Spec.Containers[0].Env = []v1.EnvVar{{Name: "MY_DB_PORT", Value: "custom"}}
	got, err := s.translate(pod)
	if err != nil || got.Env["MY_DB_PORT"] != "custom" {
		t.Fatalf("explicit env: %v %v", got.Env, err)
	}
	pod.Spec.EnableServiceLinks = new(false)
	if env := s.env(pod); env["MY_DB_PORT"] != "" || env["KUBERNETES_SERVICE_PORT"] != "6443" {
		t.Fatal(env)
	}
	pod.Spec.EnableServiceLinks = nil
	pod.Namespace = "other"
	if s.env(pod)["MY_DB_PORT"] != "" {
		t.Fatal("cross-namespace link")
	}
}

func TestServiceWatch(t *testing.T) {
	ctx := t.Context()
	svc, es := servicePair("team", "db", "10.0.0.3", 80, 8080)
	k := fake.NewSimpleClientset(svc, es)
	updates := make(chan map[string][]string, 10)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct{ Records map[string][]string }
		if r.URL.Path != "/pod_dns_set" || json.NewDecoder(r.Body).Decode(&req) != nil {
			t.Error("bad snapshot request")
		}
		updates <- req.Records
		w.Write([]byte(`{"result":{}}`))
	}))
	defer server.Close()
	var s services
	if err := s.start(ctx, k, client{tools: server.URL + "/"}); err != nil {
		t.Fatal(err)
	}
	wait := func(want ...string) {
		t.Helper()
		timeout := time.After(5 * time.Second)
		for {
			select {
			case records := <-updates:
				if slices.Equal(records["db.team.svc.cluster.local"], want) {
					return
				}
			case <-timeout:
				t.Fatalf("waiting for %v", want)
			}
		}
	}
	wait("10.0.0.3")
	es.Endpoints[0].Addresses = []string{"10.0.0.5"}
	if _, err := k.DiscoveryV1().EndpointSlices("team").Update(ctx, es, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	wait("10.0.0.5")
	if err := k.CoreV1().Services("team").Delete(ctx, "db", metav1.DeleteOptions{}); err != nil {
		t.Fatal(err)
	}
	wait()
}
