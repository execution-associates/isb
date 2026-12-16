package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"
	"time"

	v1 "k8s.io/api/core/v1"
	netv1 "k8s.io/api/networking/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
)

func TestPolicySnapshot(t *testing.T) {
	pod := func(ns, name, ip string, port int32) *v1.Pod {
		return &v1.Pod{ObjectMeta: metav1.ObjectMeta{Namespace: ns, Name: name, Labels: map[string]string{"app": name}}, Spec: v1.PodSpec{NodeName: "isb", Containers: []v1.Container{{Ports: []v1.ContainerPort{{Name: "web", ContainerPort: port}}}}}, Status: v1.PodStatus{PodIP: ip}}
	}
	pods := []any{pod("a", "server", "10.0.0.1", 8080), pod("a", "client", "10.0.0.2", 8081), pod("b", "client", "10.0.0.3", 8082), pod("b", "other", "10.0.0.4", 8083), pod("a", "client", "", 8084)}
	namespaces := []any{&v1.Namespace{ObjectMeta: metav1.ObjectMeta{Name: "a"}}, &v1.Namespace{ObjectMeta: metav1.ObjectMeta{Name: "b", Labels: map[string]string{"team": "blue"}}}}
	const same = `"ingress":[{"from":[{"podSelector":{}}]}]`
	const all = `"ingress":[{}]`
	const deny = `"policyTypes":["Ingress"]`
	const open = `{"isolated":false}`
	const isolated = `{"isolated":true}`
	for _, tc := range []struct {
		name    string
		specs   []string
		in, out string
	}{
		{"unselected", nil, "", ""},
		{"default deny", []string{deny}, isolated, open},
		{"only egress", []string{`"policyTypes":["Egress"]`}, open, isolated},
		{"implicit types", []string{`"egress":[{}]`}, isolated, `{"isolated":true,"rules":[{"peers":["0.0.0.0/0"]}]}`},
		{"additive", []string{deny, same, all}, `{"isolated":true,"rules":[{"peers":["10.0.0.1","10.0.0.2"]},{"peers":["0.0.0.0/0"]}]}`, open},
		{"selector misses", []string{`"ingress":[{"from":[{"podSelector":{"matchLabels":{"app":"missing"}}}]}]`}, isolated, open},
		{"same namespace label", []string{`"ingress":[{"from":[{"podSelector":{"matchLabels":{"app":"client"}}}],"ports":[{"port":"web"}]}]`}, `{"isolated":true,"rules":[{"peers":["10.0.0.2"],"protocol":"TCP","port":8080}]}`, open},
		{"and across selectors", []string{`"ingress":[{"from":[{"namespaceSelector":{"matchLabels":{"team":"blue"}},"podSelector":{"matchExpressions":[{"key":"app","operator":"In","values":["client"]}]}}],"ports":[{"protocol":"UDP","port":53,"endPort":56}]}]`}, `{"isolated":true,"rules":[{"peers":["10.0.0.3"],"protocol":"UDP","port":53,"end_port":56}]}`, open},
		{"or across peers", []string{`"ingress":[{"from":[{"podSelector":{"matchLabels":{"app":"client"}}},{"namespaceSelector":{"matchLabels":{"team":"blue"}}}]}]`}, `{"isolated":true,"rules":[{"peers":["10.0.0.2","10.0.0.3","10.0.0.4"]}]}`, open},
		{"named egress", []string{`"egress":[{"to":[{"podSelector":{"matchLabels":{"app":"client"}}}],"ports":[{"port":"web"}]}]`}, isolated, `{"isolated":true,"rules":[{"peers":["10.0.0.2"],"protocol":"TCP","port":8081}]}`},
		{"ipBlock exceptions", []string{`"ingress":[{"from":[{"ipBlock":{"cidr":"10.0.0.0/24","except":["10.0.0.0/26","10.0.0.128/27"]}}],"ports":[{"protocol":"UDP"}]}]`}, `{"isolated":true,"rules":[{"peers":["10.0.0.160/27","10.0.0.192/26","10.0.0.64/26"],"protocol":"UDP"}]}`, open},
		{"unsupported grants stay closed", []string{`"ingress":[{"ports":[{"protocol":"SCTP"},{"port":"unknown"}]}]`}, isolated, open},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var policies []any
			for _, s := range tc.specs {
				p := &netv1.NetworkPolicy{}
				p.Namespace = "a"
				if err := json.Unmarshal([]byte(`{"podSelector":{"matchLabels":{"app":"server"}},`+s+`}`), &p.Spec); err != nil {
					t.Fatal(err)
				}
				policies = append(policies, p)
			}
			got := policySnapshot(pods, namespaces, policies)
			if tc.in == "" && len(got) == 0 {
				return
			}
			want := podACL{Name: "server", Namespace: "a"}
			if err := json.Unmarshal([]byte(tc.in), &want.Ingress); err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal([]byte(tc.out), &want.Egress); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(got, []podACL{want}) {
				t.Fatalf("got %+v want %+v", got, want)
			}
		})
	}
}

func TestNetworkPolicyWatch(t *testing.T) {
	ctx := t.Context()
	target := &v1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "web", Namespace: "demo", UID: "123"}, Spec: v1.PodSpec{NodeName: "isb"}}
	ns := &v1.Namespace{ObjectMeta: metav1.ObjectMeta{Name: "outside"}}
	peer := &v1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "peer", Namespace: ns.Name}, Spec: v1.PodSpec{NodeName: "isb"}, Status: v1.PodStatus{PodIP: "10.2.3.4"}}
	policy := &netv1.NetworkPolicy{ObjectMeta: metav1.ObjectMeta{Name: "access", Namespace: "demo"}}
	policy.Spec.Ingress = []netv1.NetworkPolicyIngressRule{{From: []netv1.NetworkPolicyPeer{{NamespaceSelector: &metav1.LabelSelector{MatchLabels: map[string]string{"allow": "yes"}}}}}}
	k := fake.NewSimpleClientset(target, ns, peer, policy)
	updates := make(chan []podACL, 16)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct{ Pods []podACL }
		if r.URL.Path != "/pod_acl_set" || json.NewDecoder(r.Body).Decode(&req) != nil || req.Pods == nil {
			t.Error("invalid snapshot")
		}
		updates <- req.Pods
		w.Write([]byte(`{"result":{}}`))
	}))
	defer server.Close()
	if err := watchPolicies(ctx, k, client{tools: server.URL + "/"}); err != nil {
		t.Fatal(err)
	}
	wait := func(expect string) {
		t.Helper()
		timeout := time.After(5 * time.Second)
		for {
			select {
			case <-timeout:
				t.Fatalf("waiting for %s", expect)
			case a := <-updates:
				if len(a) == 0 && expect == "open" {
					return
				}
				if len(a) != 1 || a[0].UID != "123" || !a[0].Ingress.Isolated {
					t.Fatalf("unexpected snapshot %+v", a)
				}
				rules := a[0].Ingress.Rules
				if len(rules) == 0 && expect == "closed" || len(rules) == 1 && rules[0].Peers[0] == expect {
					return
				}
			}
		}
	}
	wait("closed")
	ns.Labels = map[string]string{"allow": "yes"}
	if _, err := k.CoreV1().Namespaces().Update(ctx, ns, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	wait(peer.Status.PodIP)
	if err := k.CoreV1().Pods(ns.Name).Delete(ctx, peer.Name, metav1.DeleteOptions{}); err != nil {
		t.Fatal(err)
	}
	wait("closed")
	if err := k.NetworkingV1().NetworkPolicies("demo").Delete(ctx, policy.Name, metav1.DeleteOptions{}); err != nil {
		t.Fatal(err)
	}
	wait("open")
}
