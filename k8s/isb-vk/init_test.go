package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/kubernetes/fake"
)

func TestInitTranslation(t *testing.T) {
	cm := &v1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Namespace: "team", Name: "settings"}, Data: map[string]string{"key": "value"}}
	p, ch := volumeProvider(t, fake.NewClientset(cm))
	pod := examplePod()
	ref := v1.LocalObjectReference{Name: "settings"}
	pod.Spec.Volumes = []v1.Volume{
		{Name: "shared", VolumeSource: v1.VolumeSource{EmptyDir: &v1.EmptyDirVolumeSource{}}},
		{Name: "settings", VolumeSource: v1.VolumeSource{ConfigMap: &v1.ConfigMapVolumeSource{LocalObjectReference: ref}}},
	}
	pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: "shared", MountPath: "/app", ReadOnly: true}}
	pod.Spec.InitContainers = []v1.Container{{Name: "copy", Image: "busybox", Command: []string{"echo", "$(key)"}, EnvFrom: []v1.EnvFromSource{{ConfigMapRef: &v1.ConfigMapEnvSource{LocalObjectReference: ref}}}, VolumeMounts: []v1.VolumeMount{{Name: "shared", MountPath: "/out"}, {Name: "settings", MountPath: "/in"}}}}
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	init := s.Init[0].Spec
	if init.Image != "docker:busybox" || init.Restart != "on-failure" || init.Entrypoint[1] != "value" || s.Env["key"] != "" || init.EmptyDirs[0].Name != s.EmptyDirs[0].Name || init.EmptyDirs[0].Path != "/out" || !s.EmptyDirs[0].ReadOnly || len(s.Dirs) != 0 {
		t.Fatal("incorrect init translation")
	}
	checkFile(t, init, "/in/key", "value", 0644)
	pod.Spec.InitContainers[0].RestartPolicy = new(v1.ContainerRestartPolicyAlways)
	if vm, err := p.services.translate(pod); err != nil || !vm.Init[0].Sidecar || len(vm.Containers) != 1 {
		t.Fatal("restartable sidecar needs a pod VM")
	}
}

func TestInitProgressAndLogs(t *testing.T) {
	ctx := t.Context()
	pod := examplePod()
	pod.Spec.InitContainers = []v1.Container{{Name: "copy", Image: "busybox"}, {Name: "check", Image: "alpine"}}
	key := types.NamespacedName{Namespace: pod.Namespace, Name: pod.Name}
	row := status{Namespace: pod.Namespace, Name: pod.Name, UID: pod.UID, Initializing: true, Instance: "first", Phase: v1.PodPending, Init: []status{{Name: "copy", Instance: "first", Phase: v1.PodRunning, Restarts: 1}}}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/pod_logs":
			var args struct{ Name string }
			if err := json.NewDecoder(r.Body).Decode(&args); err != nil || args.Name != "first" {
				t.Error("wrong log instance")
			}
			fmt.Fprint(w, `{"result":{"lines":["copied"]}}`)
		case "/pod_apply", "/pod_status":
			_ = json.NewEncoder(w).Encode(map[string]any{"result": map[string]any{"pods": []status{row}}})
		default:
			t.Errorf("unexpected %s", r.URL.Path)
		}
	}))
	defer srv.Close()
	p := provider{client: client{srv.URL + "/", "fake"}}
	var got v1.PodStatus
	p.notify = func(pod *v1.Pod) { got = pod.Status }
	if err := p.CreatePod(ctx, pod); err != nil {
		t.Fatal(err)
	}
	if got.InitContainerStatuses[0].State.Running == nil || got.InitContainerStatuses[0].RestartCount != 1 || got.InitContainerStatuses[1].State.Waiting == nil || got.ContainerStatuses[0].State.Waiting == nil || got.Conditions[1].Status != v1.ConditionFalse || p.advanceInit(key) {
		t.Fatalf("initial state %+v", got)
	}
	row.Init[0].Phase = v1.PodSucceeded
	p.syncStatuses(ctx)
	if !p.advanceInit(key) {
		t.Fatal("did not advance after success")
	}
	row.Instance = "second"
	row.Init = append(row.Init, status{Name: "check", Instance: "second", Phase: v1.PodPending, Message: "CrashLoopBackOff"})
	if err := p.refresh(ctx, key); err != nil {
		t.Fatal(err)
	}
	if p.advanceInit(key) || got.InitContainerStatuses[1].State.Waiting.Reason != "CrashLoopBackOff" || got.Phase != v1.PodPending {
		t.Fatal("advanced during backoff")
	}
	row.Phase = v1.PodFailed
	row.Init[1].Phase = v1.PodFailed
	row.Init[1].ExitCode = new(int32(7))
	failed := row.podStatus(pod)
	if failed.Phase != v1.PodFailed || failed.InitContainerStatuses[1].State.Terminated.ExitCode != 7 || failed.ContainerStatuses[0].State.Waiting == nil {
		t.Fatal("incorrect init failure")
	}
	row.Init[1].Phase = v1.PodSucceeded
	row.Init[1].ExitCode = new(int32(0))
	row.Phase = v1.PodRunning
	row.Instance = "app"
	row.Initializing = false
	p.syncStatuses(ctx)
	if got.Conditions[1].Status != v1.ConditionTrue || got.ContainerStatuses[0].State.Running == nil || !got.InitContainerStatuses[1].Ready || p.advanceInit(key) {
		t.Fatal("incorrect app transition")
	}
	logs, err := p.GetContainerLogs(ctx, pod.Namespace, pod.Name, "copy", api.ContainerLogOpts{})
	if err != nil {
		t.Fatal(err)
	}
	defer logs.Close()
	if data, err := io.ReadAll(logs); err != nil || string(data) != "copied\n" {
		t.Fatal("init log missing")
	}
}

func TestNativeSharedMemory(t *testing.T) {
	p, ch := volumeProvider(t, fake.NewClientset())
	pod := examplePod()
	pod.Spec.Volumes = []v1.Volume{{Name: "shm", VolumeSource: v1.VolumeSource{EmptyDir: &v1.EmptyDirVolumeSource{Medium: v1.StorageMediumMemory}}}}
	mounts := []v1.VolumeMount{{Name: "shm", MountPath: "/dev/shm"}}
	pod.Spec.Containers[0].VolumeMounts = mounts
	pod.Spec.InitContainers = []v1.Container{{Name: "init", Image: "busybox", VolumeMounts: mounts}}
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	for _, stage := range []spec{s, s.Init[0].Spec} {
		if len(stage.Dirs) != 0 || len(stage.EmptyDirs) != 0 {
			t.Fatal("projected a volume over the native shared memory mount")
		}
	}
}
