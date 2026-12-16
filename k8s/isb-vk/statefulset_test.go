package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/kubernetes/fake"
	corelisters "k8s.io/client-go/listers/core/v1"
	"k8s.io/client-go/tools/cache"
)

func TestHeadlessPodBeforeReady(t *testing.T) {
	svc, es := servicePair("team", "web", "10.0.0.2", 80, 80)
	svc.Spec.ClusterIP = v1.ClusterIPNone
	ep := &es.Endpoints[0]
	ep.Hostname = new("web-0")
	ep.Conditions.Ready = new(false)
	records := func() map[string][]string { return snapshot([]any{svc}, []any{es}).records }
	if len(records()) != 0 {
		t.Fatal("unready endpoint published by default")
	}
	svc.Spec.PublishNotReadyAddresses = true
	for _, ip := range []string{"10.0.0.2", "10.0.0.3"} {
		ep.Addresses = []string{ip}
		got := records()
		for _, host := range []string{"web.team.svc.cluster.local", "web-0.web.team.svc.cluster.local"} {
			if !slices.Equal(got[host], ep.Addresses) {
				t.Fatalf("%s: %v", host, got)
			}
		}
	}
	es.Endpoints = nil
	if len(records()) != 0 {
		t.Fatal("stale hostname after deletion")
	}
}

func TestStatefulOrdinals(t *testing.T) {
	ctx := t.Context()
	k := fake.NewClientset()
	for _, name := range []string{"web-0", "web-1"} {
		c := testClaim()
		c.Name = "data-" + name
		c.UID = types.UID("claim-" + name)
		c.Status.Phase = v1.ClaimBound
		c.Spec.VolumeName = "pvc-" + string(c.UID)
		pv := &v1.PersistentVolume{ObjectMeta: metav1.ObjectMeta{Name: c.Spec.VolumeName, Annotations: map[string]string{provisionedBy: driver}}, Spec: v1.PersistentVolumeSpec{StorageClassName: storageClass, ClaimRef: &v1.ObjectReference{Name: c.Name, Namespace: c.Namespace, UID: c.UID}, PersistentVolumeSource: v1.PersistentVolumeSource{CSI: &v1.CSIPersistentVolumeSource{Driver: driver, VolumeHandle: c.Spec.VolumeName}}}, Status: v1.PersistentVolumeStatus{Phase: v1.VolumeBound}}
		if err := k.Tracker().Add(c); err != nil {
			t.Fatal(err)
		}
		if err := k.Tracker().Add(pv); err != nil {
			t.Fatal(err)
		}
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var a struct {
			Name string
			UID  types.UID
			Spec spec
		}
		if r.URL.Path != "/pod_apply" || json.NewDecoder(r.Body).Decode(&a) != nil {
			t.Errorf("unexpected call %s", r.URL.Path)
			return
		}
		if a.Spec.Hostname != a.Name || a.Spec.Subdomain != "web" || len(a.Spec.Volumes) != 1 || a.Spec.Volumes[0].Name != "pvc-claim-"+a.Name {
			t.Errorf("wrong identity or claim for %s", a.Name)
		}
		row := status{Name: a.Name, Namespace: "team", UID: a.UID, Instance: "pod-team-" + a.Name, Phase: v1.PodRunning, IP: "10.0.0.2", Ready: a.UID != "first"}
		json.NewEncoder(w).Encode(map[string]any{"result": map[string]any{"pods": []status{row}}})
	}))
	defer server.Close()
	p := &provider{client: client{server.URL + "/", "fake"}}
	p.volumes.kube = k
	create := func(name, uid string, ready bool) *v1.Pod {
		t.Helper()
		pod := examplePod()
		pod.Name, pod.UID = name, types.UID(uid)
		pod.Spec.Hostname, pod.Spec.Subdomain = name, "web"
		pod.Spec.Volumes = []v1.Volume{{Name: "data", VolumeSource: v1.VolumeSource{PersistentVolumeClaim: &v1.PersistentVolumeClaimVolumeSource{ClaimName: "data-" + name}}}}
		pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: "data", MountPath: "/data"}}
		if err := p.CreatePod(ctx, pod); err != nil {
			t.Fatal(err)
		}
		got, err := p.GetPod(ctx, "team", name)
		if err != nil || got.UID != pod.UID || got.Status.PodIP == "" || got.Status.Phase != v1.PodRunning || !slices.ContainsFunc(got.Status.Conditions, func(c v1.PodCondition) bool { return c.Type == v1.PodReady && (c.Status == v1.ConditionTrue) == ready }) {
			t.Fatalf("%s readiness: %+v %v", name, got, err)
		}
		return got
	}
	// Parallel permits a second ordinal while the first is unready. The
	// OrderedReady controller waits for that same PodReady condition.
	old := create("web-0", "first", false)
	create("web-1", "second", true)
	index := cache.NewIndexer(cache.MetaNamespaceKeyFunc, cache.Indexers{})
	p.pods = corelisters.NewPodLister(index)
	replacement := old.DeepCopy()
	replacement.UID = "replacement"
	if err := index.Add(replacement); err != nil {
		t.Fatal(err)
	}
	if _, err := p.GetPod(ctx, "team", "web-0"); !errdefs.IsNotFound(err) {
		t.Fatal("VK could reuse a previous UID with an identical spec")
	}
	if err := p.refresh(ctx, types.NamespacedName{Namespace: "team", Name: "web-0"}); err != nil {
		t.Fatal(err)
	}
	if err := p.DeletePod(ctx, old); err != nil {
		t.Fatal(err)
	}
	if got, err := p.GetPod(ctx, "team", "web-0"); err != nil || got.UID != "replacement" {
		t.Fatal("late delete removed replacement")
	}
}
