package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/tools/record"
	"k8s.io/client-go/util/exec"
)

func TestImages(t *testing.T) {
	for input, want := range map[string]string{
		"nginx:1.27": "docker:nginx:1.27", "org/web": "docker:org/web", "docker.io/library/nginx": "docker:library/nginx", "ghcr.io/x/y:t": "ghcr:x/y:t", "registry.example/app:v2": "oci:registry.example/app:v2", "localhost:5000/x:y": "oci:localhost:5000/x:y",
	} {
		if got := imageRef(input); got != want {
			t.Errorf("%s => %s, want %s", input, got, want)
		}
	}
}

func examplePod() *v1.Pod {
	return &v1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "web", Namespace: "team", UID: "abc"}, Spec: v1.PodSpec{Containers: []v1.Container{{Name: "app", Image: "nginx:1.27"}}}}
}

func TestUnsupported(t *testing.T) {
	for reason, modify := range map[string]func(*v1.PodSpec){
		"exactly one": func(p *v1.PodSpec) { p.Containers = append(p.Containers, v1.Container{Name: "sidecar"}) },
		"init":        func(p *v1.PodSpec) { p.InitContainers = p.Containers },
		"valueFrom":   func(p *v1.PodSpec) { p.Containers[0].Env = []v1.EnvVar{{Name: "X", ValueFrom: &v1.EnvVarSource{}}} },
		"hostPID":     func(p *v1.PodSpec) { p.HostPID = true },
		"privileged":  func(p *v1.PodSpec) { p.Containers[0].SecurityContext = &v1.SecurityContext{Privileged: new(true)} },
	} {
		t.Run(reason, func(t *testing.T) {
			pod := examplePod()
			modify(&pod.Spec)
			recorder := record.NewFakeRecorder(1)
			p := provider{events: recorder}
			if err := p.CreatePod(t.Context(), pod); err != nil {
				t.Fatal(err)
			}
			s, err := p.GetPodStatus(t.Context(), "team", "web")
			if err != nil || s.Phase != v1.PodFailed || s.Reason != "UnsupportedPod" || !strings.Contains(s.Message, reason) {
				t.Fatalf("status %+v, %v", s, err)
			}
			select {
			case e := <-recorder.Events:
				if !strings.Contains(e, "Warning UnsupportedPod") || !strings.Contains(e, reason) {
					t.Fatal(e)
				}
			default:
				t.Fatal("missing event")
			}
		})
	}
}

type buffer struct{ strings.Builder }

func (*buffer) Close() error { return nil }

type streams struct{ out, err buffer }

func (s *streams) Stdout() io.WriteCloser    { return &s.out }
func (s *streams) Stderr() io.WriteCloser    { return &s.err }
func (*streams) Stdin() io.Reader            { return nil }
func (*streams) TTY() bool                   { return false }
func (*streams) Resize() <-chan api.TermSize { return nil }

func TestLifecycle(t *testing.T) {
	ctx := t.Context()
	pod := examplePod()
	pod.Spec.RestartPolicy = v1.RestartPolicyOnFailure
	pod.DeletionGracePeriodSeconds = new(int64(7))
	c := &pod.Spec.Containers[0]
	c.Command = []string{"/run"}
	c.Args = []string{"a b"}
	c.WorkingDir = "/srv"
	c.Env = []v1.EnvVar{{Name: "PORT", Value: "80"}}
	c.Resources.Limits = v1.ResourceList{v1.ResourceCPU: resource.MustParse("500m"), v1.ResourceMemory: resource.MustParse("128Mi")}
	const running = `{"pods":[{"name":"web","namespace":"team","uid":"abc","instance":"pod-team-web","phase":"Running","ip":"10.0.0.1","ready":true,"started_at":123,"restarts":2,"exit_code":null}]}`
	const query = `{"name":"web","namespace":"team"}`
	type call struct{ tool, body, result string }
	lookup := call{"pod_status", query, running}
	steps := []call{
		{"pod_apply", `{"name":"web","namespace":"team","uid":"abc","spec":{"dns_search":["team.svc.cluster.local","svc.cluster.local","cluster.local"],"image":"docker:nginx:1.27","entrypoint":["/run"],"command":["a b"],"working_dir":"/srv","env":{"PORT":"80"},"restart":"on-failure","cpus":"1","mem_limit":"134217728"}}`, running},
		lookup, {"pod_status", `{}`, running}, lookup,
		{"pod_logs", `{"name":"pod-team-web","tail":2,"since":"10s"}`, `{"lines":["one","two"]}`}, lookup,
		{"instance_exec", `{"name":"pod-team-web","argv":["echo","a b"]}`, `{"exit_code":3,"stdout":"out","stderr":"err","timed_out":false,"truncated":false}`}, lookup,
		{"pod_delete", `{"name":"pod-team-web","uid":"abc","grace_seconds":7}`, `{}`},
		{"pod_status", query, `{"pods":[]}`},
	}
	requests := make(chan call, len(steps))
	for _, step := range steps {
		requests <- step
	}
	close(requests)
	const prefix = "/orgs/demo/api/v1/tools/"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		step, ok := <-requests
		if !ok || r.Method != "POST" || r.URL.Path != prefix+step.tool || r.Header.Get("Authorization") != "Bearer fake" || r.Header.Get("Content-Type") != "application/json" {
			t.Errorf("unexpected request %s %s, want %s", r.Method, r.URL.Path, step.tool)
		}
		var got, want any
		if json.NewDecoder(r.Body).Decode(&got) != nil || json.Unmarshal([]byte(step.body), &want) != nil || !reflect.DeepEqual(got, want) {
			t.Errorf("%s got %v want %v", step.tool, got, want)
		}
		fmt.Fprintf(w, `{"result":%s}`, step.result)
	}))
	defer server.Close()
	p := provider{client: client{server.URL + prefix, "fake"}}
	if err := p.CreatePod(ctx, pod); err != nil {
		t.Fatal(err)
	}
	s, err := p.GetPodStatus(ctx, "team", "web")
	if err != nil {
		t.Fatal(err)
	}
	if s.Phase != v1.PodRunning || s.PodIP != "10.0.0.1" || s.StartTime.Unix() != 123 || len(s.ContainerStatuses) != 1 || len(s.Conditions) != 4 || s.Conditions[3].Status != v1.ConditionTrue {
		t.Fatalf("status %+v", s)
	}
	if cs := s.ContainerStatuses[0]; cs.Name != "app" || cs.State.Running == nil || cs.RestartCount != 2 || !cs.Ready {
		t.Fatal(cs)
	}
	if list, err := p.GetPods(ctx); err != nil || len(list) != 1 || list[0].UID != pod.UID {
		t.Fatal(list, err)
	}
	logs, err := p.GetContainerLogs(ctx, "team", "web", "app", api.ContainerLogOpts{Tail: 2, SinceSeconds: 10})
	if err != nil {
		t.Fatal(err)
	}
	defer logs.Close()
	if data, err := io.ReadAll(logs); err != nil || string(data) != "one\ntwo\n" {
		t.Fatal(string(data), err)
	}
	streams := &streams{}
	err = p.RunInContainer(ctx, "team", "web", "app", []string{"echo", "a b"}, streams)
	if exit, ok := err.(exec.ExitError); !ok || exit.ExitStatus() != 3 || streams.out.String() != "out" || streams.err.String() != "err" {
		t.Fatalf("exec: %v", err)
	}
	for range 2 {
		if err := p.DeletePod(ctx, pod); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := p.GetPod(ctx, "team", "web"); !errdefs.IsNotFound(err) || len(requests) != 0 {
		t.Fatal(err, len(requests))
	}
}

func TestStates(t *testing.T) {
	for _, phase := range []v1.PodPhase{v1.PodPending, v1.PodUnknown, v1.PodSucceeded, v1.PodFailed} {
		r := status{Phase: phase, Message: "message"}
		if phase == v1.PodFailed {
			r.ExitCode = new(int32(42))
		}
		s := r.podStatus(examplePod())
		state := s.ContainerStatuses[0].State
		if s.Phase != phase || s.Message != "message" || s.Conditions[3].Status != v1.ConditionFalse {
			t.Fatal(s)
		}
		switch phase {
		case v1.PodSucceeded:
			if state.Terminated.ExitCode != 0 {
				t.Fatal(state)
			}
		case v1.PodFailed:
			if state.Terminated.ExitCode != 42 {
				t.Fatal(state)
			}
		default:
			if state.Waiting == nil {
				t.Fatal(state)
			}
		}
	}
}

func TestStaleUID(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/pod_status" {
			t.Errorf("unexpected call %s", r.URL.Path)
		}
		fmt.Fprint(w, `{"result":{"pods":[{"name":"web","namespace":"team","uid":"replacement","instance":"pod-team-web"}]}}`)
	}))
	defer server.Close()
	p := provider{client: client{server.URL + "/", "fake"}}
	if err := p.DeletePod(t.Context(), examplePod()); err != nil {
		t.Fatal(err)
	}
}

func TestAPIError(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusBadRequest)
		fmt.Fprint(w, `{"error":"invalid","message":"invalid image"}`)
	}))
	defer server.Close()
	p := provider{client: client{server.URL + "/", "fake"}}
	if err := p.CreatePod(t.Context(), examplePod()); !errdefs.IsInvalidInput(err) || !strings.Contains(err.Error(), "invalid image") {
		t.Fatal(err)
	}
	if _, err := p.GetPod(t.Context(), "team", "web"); !errdefs.IsNotFound(err) {
		t.Fatal("cached unsuccessful apply")
	}
}

func TestPendingDuringColdApply(t *testing.T) {
	started, release := make(chan struct{}), make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		close(started)
		<-release
		http.Error(w, `{"error":"internal","message":"pull failed"}`, http.StatusInternalServerError)
	}))
	defer server.Close()
	p := provider{client: client{server.URL + "/", "fake"}}
	pod := examplePod()
	done := make(chan error, 1)
	go func() { done <- p.CreatePod(t.Context(), pod) }()
	<-started
	s, err := p.GetPodStatus(t.Context(), pod.Namespace, pod.Name)
	_, lookup := p.GetPod(t.Context(), pod.Namespace, pod.Name)
	close(release)
	if err != nil || s == nil || s.Phase != v1.PodPending || !errdefs.IsNotFound(lookup) {
		t.Errorf("during apply: status %+v, err %v, lookup %v", s, err, lookup)
	}
	if err := <-done; err == nil {
		t.Fatal("expected failed apply")
	}
	if _, err := p.GetPodStatus(t.Context(), pod.Namespace, pod.Name); !errdefs.IsNotFound(err) {
		t.Fatalf("after failed apply: %v", err)
	}
}

func TestArgumentsUseImageEntrypoint(t *testing.T) {
	pod := examplePod()
	pod.Spec.Containers[0].Args = []string{"check", "api"}
	pod.Spec.Containers[0].ImagePullPolicy = v1.PullIfNotPresent
	s, err := new(services).translate(pod)
	if err != nil || !s.PreferCached || !s.AppendArgs || !reflect.DeepEqual(s.Command, []string{"check", "api"}) {
		t.Fatalf("args-only pod: %+v, %v", s, err)
	}
}
