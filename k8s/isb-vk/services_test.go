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
	svc := &v1.Service{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: ns}, Spec: v1.ServiceSpec{ClusterIP: "10.0.0.194", Ports: []v1.ServicePort{{Name: "http-api", Port: port}}}}
	es := &discovery.EndpointSlice{ObjectMeta: metav1.ObjectMeta{Name: name + "-1", Namespace: ns, Labels: map[string]string{discovery.LabelServiceName: name}}, AddressType: discovery.AddressTypeIPv4, Ports: []discovery.EndpointPort{{Name: new("http-api"), Port: &target}}, Endpoints: []discovery.Endpoint{{Addresses: []string{ip}}}}
	return svc, es
}

func TestServiceRecordsAndLinks(t *testing.T) {
	api, ka := servicePair("default", "kubernetes", "10.0.0.7", 443, 6443)
	api.Spec.ClusterIP = "10.0.0.193"
	svc, es := servicePair("team", "my-db", "10.0.0.3", 80, 8080)
	headless := svc.DeepCopy()
	headless.Name = "headless"
	headless.Spec.ClusterIP = v1.ClusterIPNone
	hs := es.DeepCopy()
	hs.Labels[discovery.LabelServiceName] = headless.Name
	hs.Endpoints[0].Hostname = new("db-0")
	es.Endpoints = append(es.Endpoints, discovery.Endpoint{Addresses: []string{"10.0.0.2"}, Conditions: discovery.EndpointConditions{Ready: new(false)}})
	second := es.DeepCopy()
	second.Endpoints = []discovery.Endpoint{{Addresses: []string{"10.0.0.4", "10.1.0.3"}}}
	second.Ports[0].Port = new(int32(8081))
	view := snapshot([]any{api, svc, headless}, []any{second, es, ka, hs})
	if len(view.vips) != 2 || !slices.Equal(view.vips[1].Ports[0].Backends, []vipBackend{{"10.0.0.4", 8081}, {"10.0.0.3", 8080}}) {
		t.Fatalf("routes: %+v", view.vips)
	}
	for name, want := range map[string][]string{"my-db.team.svc.cluster.local": {"10.0.0.194"}, "headless.team.svc.cluster.local": {"10.0.0.3"}, "db-0.headless.team.svc.cluster.local": {"10.0.0.3"}, "kubernetes.default.svc.cluster.local": {"10.0.0.193"}} {
		if !slices.Equal(view.records[name], want) {
			t.Fatalf("%s: %v", name, view.records)
		}
	}
	var s services
	s.current.Store(view)
	pod := examplePod()
	env := s.env(pod)
	for key, want := range map[string]string{"KUBERNETES_SERVICE_HOST": "10.0.0.193", "KUBERNETES_SERVICE_PORT": "443", "MY_DB_PORT": "tcp://10.0.0.194:80", "MY_DB_PORT_80_TCP_ADDR": "10.0.0.194", "MY_DB_SERVICE_PORT_HTTP_API": "80"} {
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
	if env := s.env(pod); len(env) != 2 || env["KUBERNETES_SERVICE_PORT"] != "443" {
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
	updates := make(chan []serviceVIP, 10)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/service_vip_set":
			var req struct{ Services []serviceVIP }
			if json.NewDecoder(r.Body).Decode(&req) != nil || req.Services == nil {
				t.Error("invalid VIP snapshot")
			}
			updates <- req.Services
		case "/ingress_set":
		case "/pod_dns_set":
			var req struct{ Records map[string][]string }
			if json.NewDecoder(r.Body).Decode(&req) != nil || (len(req.Records) > 0 && !slices.Equal(req.Records["db.team.svc.cluster.local"], []string{"10.0.0.194"})) {
				t.Error("invalid DNS snapshot")
			}
		default:
			t.Error(r.URL.Path)
		}
		w.Write([]byte(`{"result":{}}`))
	}))
	defer server.Close()
	var s services
	if err := s.start(ctx, k, client{tools: server.URL + "/"}, nil); err != nil {
		t.Fatal(err)
	}
	wait := func(want ...string) {
		t.Helper()
		timeout := time.After(5 * time.Second)
		for {
			select {
			case routes := <-updates:
				var got []string
				if len(routes) > 0 {
					got = append(got, routes[0].IP)
					for _, b := range routes[0].Ports[0].Backends {
						got = append(got, b.IP)
					}
				}
				if slices.Equal(got, want) {
					return
				}
			case <-timeout:
				t.Fatalf("waiting for %v", want)
			}
		}
	}
	wait("10.0.0.194", "10.0.0.3")
	es.Endpoints[0].Addresses = []string{"10.0.0.5"}
	if _, err := k.DiscoveryV1().EndpointSlices("team").Update(ctx, es, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	wait("10.0.0.194", "10.0.0.5")
	es.Endpoints[0].Conditions.Ready = new(false)
	if _, err := k.DiscoveryV1().EndpointSlices("team").Update(ctx, es, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	wait("10.0.0.194")
	if err := k.CoreV1().Services("team").Delete(ctx, "db", metav1.DeleteOptions{}); err != nil {
		t.Fatal(err)
	}
	wait()
}

func TestServiceWithoutReadyTCPBackends(t *testing.T) {
	svc, es := servicePair("default", "kubernetes", "10.0.0.7", 443, 6443)
	svc.Spec.Ports = append(svc.Spec.Ports, v1.ServicePort{Name: "dns", Port: 53, Protocol: v1.ProtocolUDP})
	es.Ports[0].Protocol = new(v1.ProtocolUDP)
	for _, slicesIn := range [][]any{nil, {es}} {
		view := snapshot([]any{svc}, slicesIn)
		if view.api["KUBERNETES_SERVICE_HOST"] != "10.0.0.194" || view.api["KUBERNETES_SERVICE_PORT"] != "443" || !slices.Equal(view.records["kubernetes.default.svc.cluster.local"], []string{"10.0.0.194"}) {
			t.Fatalf("unstable API links or DNS: %+v", view)
		}
		ports := view.vips[0].Ports
		if len(ports) != 1 || ports[0].Port != 443 || ports[0].Backends == nil || len(ports[0].Backends) != 0 {
			t.Fatalf("expected empty TCP listener, got %+v", ports)
		}
	}
}
