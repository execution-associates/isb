package main

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	v1 "k8s.io/api/core/v1"
)

func TestImmediateStatusAndRefresh(t *testing.T) {
	ctx := t.Context()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/pod_apply":
			fmt.Fprint(w, `{"result":{"pods":[{"name":"web","namespace":"team","uid":"abc","instance":"pod-team-web","phase":"Running","ip":"10.0.0.2"}]}}`)
		case "/pod_status":
			fmt.Fprint(w, `{"result":{"pods":[{"name":"web","namespace":"team","uid":"abc","instance":"pod-team-web","phase":"Running","ip":"10.0.0.2","ready":true}]}}`)
		case "/pod_delete":
			fmt.Fprint(w, `{"result":{}}`)
		default:
			t.Errorf("unexpected %s", r.URL.Path)
		}
	}))
	defer srv.Close()
	p := &provider{client: client{srv.URL + "/", "fake"}}
	var got *v1.Pod
	p.notify = func(pod *v1.Pod) { got = pod }
	pod := examplePod()
	if err := p.CreatePod(ctx, pod); err != nil {
		t.Fatal(err)
	}
	if got == nil || got.Status.Phase != v1.PodRunning || got.Status.ContainerStatuses[0].Ready || pod.Status.Phase != "" {
		t.Fatal("apply must publish Running immediately without changing the input")
	}
	got.Status.Phase = v1.PodFailed
	p.syncStatuses(ctx)
	if !got.Status.ContainerStatuses[0].Ready {
		t.Fatal("missing readiness transition")
	}
	if err := p.DeletePod(ctx, got); err != nil {
		t.Fatal(err)
	}
	p.syncStatuses(ctx)
	cs := got.Status.ContainerStatuses[0]
	if got.Status.Phase != v1.PodSucceeded || cs.State.Running != nil || cs.State.Terminated == nil || cs.Ready {
		t.Fatal("deletion must publish terminal status")
	}
}
