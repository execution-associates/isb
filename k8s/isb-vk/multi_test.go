package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/kubernetes/fake"
)

func TestVMTranslation(t *testing.T) {
	pod := examplePod()
	pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: "data", MountPath: "/output"}}
	pod.Spec.Containers = append(pod.Spec.Containers, v1.Container{Name: "reader", Image: "busybox", Command: []string{"echo", "$(VALUE)"}, Env: []v1.EnvVar{{Name: "VALUE", Value: "ok"}}, VolumeMounts: []v1.VolumeMount{{Name: "data", MountPath: "/in", ReadOnly: true}, {Name: "config", MountPath: "/config"}}})
	pod.Spec.Volumes = []v1.Volume{{Name: "data", VolumeSource: v1.VolumeSource{EmptyDir: &v1.EmptyDirVolumeSource{}}}, {Name: "config", VolumeSource: v1.VolumeSource{ConfigMap: &v1.ConfigMapVolumeSource{LocalObjectReference: v1.LocalObjectReference{Name: "settings"}}}}}
	pod.Spec.ImagePullSecrets = []v1.LocalObjectReference{{Name: "pull"}}
	p, ch := volumeProvider(t, fake.NewClientset(&v1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: "settings", Namespace: "team"}, Data: map[string]string{"key": "value"}}, &v1.Secret{ObjectMeta: metav1.ObjectMeta{Name: "pull", Namespace: "team"}, Data: map[string][]byte{v1.DockerConfigJsonKey: []byte(`{"auths":{"example.invalid":{"auth":"ZmFrZQ=="}}}`)}}))
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	if s.Image != "" || len(s.Containers) != 2 || len(s.RegistryAuth) != 1 {
		t.Fatal("invalid VM request")
	}
	a, b := s.Containers[0].Spec, s.Containers[1].Spec
	if b.Entrypoint[1] != "ok" || len(a.Files) != 0 || a.EmptyDirs[0].Name != b.EmptyDirs[0].Name || !b.EmptyDirs[0].ReadOnly {
		t.Fatal("incorrect per-container mounts or environment")
	}
	checkFile(t, b, "/config/key", "value", 0644)
}

func TestVMStreamsAndStatus(t *testing.T) {
	pod := examplePod()
	pod.Spec.Containers = append(pod.Spec.Containers, v1.Container{Name: "worker", Image: "busybox"})
	row := status{Name: pod.Name, Namespace: pod.Namespace, UID: pod.UID, Instance: "pod-team-web", Phase: v1.PodRunning, Containers: []status{{Name: "worker", State: v1.PodFailed, ExitCode: new(int32(7)), Restarts: 2}, {Name: "app", State: v1.PodRunning, Ready: true}}}
	s := row.podStatus(pod)
	if !s.ContainerStatuses[0].Ready || s.ContainerStatuses[1].State.Terminated.ExitCode != 7 || s.ContainerStatuses[1].RestartCount != 2 || s.Conditions[3].Status != v1.ConditionFalse {
		t.Fatal(s)
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var a struct {
			Name, Container string
			Argv            []string
		}
		if err := json.NewDecoder(r.Body).Decode(&a); err != nil {
			t.Error(err)
		}
		switch r.URL.Path {
		case "/pod_status":
			json.NewEncoder(w).Encode(map[string]any{"result": map[string]any{"pods": []status{row}}})
		case "/pod_logs":
			if a.Name != row.Instance || a.Container != "worker" {
				t.Error("wrong log target")
			}
			fmt.Fprint(w, `{"result":{"lines":["worker"]}}`)
		case "/instance_exec":
			if a.Name != row.Instance || !slices.Equal(a.Argv, []string{"podman", "exec", "app", "echo", "a b"}) {
				t.Error("wrong exec target")
			}
			fmt.Fprint(w, `{"result":{"exit_code":0}}`)
		default:
			t.Error(r.URL.Path)
		}
	}))
	defer server.Close()
	p := &provider{client: client{server.URL + "/", "fake"}}
	p.applied.Store(types.NamespacedName{Namespace: "team", Name: "web"}, pod)
	logs, err := p.GetContainerLogs(t.Context(), "team", "web", "worker", api.ContainerLogOpts{})
	if err != nil {
		t.Fatal(err)
	}
	defer logs.Close()
	data, _ := io.ReadAll(logs)
	if string(data) != "worker\n" {
		t.Fatal("wrong logs")
	}
	if err := p.RunInContainer(t.Context(), "team", "web", "app", []string{"echo", "a b"}, &streams{}); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(vmCommand("worker", nil, false, true), []string{"podman", "attach", "--sig-proxy=false", "worker"}) {
		t.Fatal("wrong attach target")
	}
}

func TestVMProjectedSubPath(t *testing.T) {
	pod := examplePod()
	pod.Spec.Containers = append(pod.Spec.Containers, v1.Container{Name: "reader", Image: "busybox"})
	pod.Spec.Volumes = []v1.Volume{{Name: "config", VolumeSource: v1.VolumeSource{ConfigMap: &v1.ConfigMapVolumeSource{LocalObjectReference: v1.LocalObjectReference{Name: "settings"}}}}}
	pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: "config", MountPath: "/etc/app/config.ini", SubPath: "key"}}
	p, ch := volumeProvider(t, fake.NewClientset(&v1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: "settings", Namespace: "team"}, Data: map[string]string{"key": "value", "sibling": "other"}}))
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch).Containers[0].Spec
	checkFile(t, s, "/etc/app/config.ini", "value", 0644)
	if len(s.Files) != 1 || len(s.Dirs) != 1 || s.Dirs[0].Path != s.Files[0].Path {
		t.Fatal("expected one file bind")
	}
	if validateVolumes(pod, false) == nil {
		t.Fatal("OCI subPath accepted")
	}
	for _, bad := range []string{"../key", "/key", "a/../key", "."} {
		pod.Spec.Containers[0].VolumeMounts[0].SubPath = bad
		if validateVolumes(pod, true) == nil {
			t.Fatalf("accepted %q", bad)
		}
	}
}

func TestVMApplyDeadline(t *testing.T) {
	vm := applyClient(spec{Containers: []initSpec{{}, {}}})
	if vm.Timeout <= 15*time.Minute || vm.CheckRedirect == nil || applyClient(spec{}).Timeout != 2*time.Minute {
		t.Fatal("VM deadline must cover guest readiness without changing other RPCs or redirect handling")
	}
}
