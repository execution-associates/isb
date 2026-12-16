package main

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/node"
	auth "k8s.io/api/authentication/v1"
	v1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes/fake"
	kt "k8s.io/client-go/testing"
	"k8s.io/client-go/tools/record"
)

func volumeProvider(t *testing.T, k *fake.Clientset) (*provider, <-chan spec) {
	t.Helper()
	applied := make(chan spec, 16)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/pod_apply" {
			var req struct{ Spec spec }
			if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
				t.Error(err)
			}
			applied <- req.Spec
		}
		fmt.Fprint(w, `{"result":{"pods":[]}}`)
	}))
	t.Cleanup(srv.Close)
	p := &provider{client: client{srv.URL + "/", "fake"}, events: record.NewFakeRecorder(5)}
	p.volumes.accounts = k.CoreV1()
	f := informers.NewSharedInformerFactory(k, 0)
	core := f.Core().V1()
	if err := p.watchVolumes(t.Context(), &node.PodControllerConfig{ConfigMapInformer: core.ConfigMaps(), SecretInformer: core.Secrets()}); err != nil {
		t.Fatal(err)
	}
	f.Start(t.Context().Done())
	for _, ok := range f.WaitForCacheSync(t.Context().Done()) {
		if !ok {
			t.Fatal("cache sync")
		}
	}
	return p, applied
}
func nextSpec(t *testing.T, ch <-chan spec) spec {
	t.Helper()
	select {
	case s := <-ch:
		return s
	case <-time.After(5 * time.Second):
		t.Fatal("missing pod_apply")
		return spec{}
	}
}
func checkFile(t *testing.T, s spec, path, value string, mode int32) {
	t.Helper()
	for _, f := range s.Files {
		if f.Path == path {
			if f.Mode != mode || f.Content != base64.StdEncoding.EncodeToString([]byte(value)) {
				t.Errorf("incorrect mode or content at %s", path)
			}
			return
		}
	}
	t.Errorf("missing %s", path)
}
func TestVolumeUpdates(t *testing.T) {
	ctx := t.Context()
	cm := &v1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: "settings", Namespace: "team"}, Data: map[string]string{"A": "first"}, BinaryData: map[string][]byte{"raw": {0, 255}}}
	sec := &v1.Secret{ObjectMeta: metav1.ObjectMeta{Name: "creds", Namespace: "team"}, Data: map[string][]byte{"B": []byte("private")}}
	k := fake.NewClientset(cm, sec)
	p, ch := volumeProvider(t, k)
	pod := examplePod()
	config := v1.LocalObjectReference{Name: cm.Name}
	secret := v1.LocalObjectReference{Name: sec.Name}
	pod.Spec.Volumes = []v1.Volume{
		{Name: "settings", VolumeSource: v1.VolumeSource{ConfigMap: &v1.ConfigMapVolumeSource{LocalObjectReference: config, DefaultMode: new(int32(0440))}}},
		{Name: "credentials", VolumeSource: v1.VolumeSource{Secret: &v1.SecretVolumeSource{SecretName: sec.Name, Optional: new(true), Items: []v1.KeyToPath{{Key: "B", Path: "sub/key", Mode: new(int32(0400))}, {Key: "missing", Path: "skip"}}}}},
		{Name: "cache", VolumeSource: v1.VolumeSource{EmptyDir: &v1.EmptyDirVolumeSource{}}},
	}
	c := &pod.Spec.Containers[0]
	c.VolumeMounts = []v1.VolumeMount{{Name: "settings", MountPath: "/etc/cfg"}, {Name: "credentials", MountPath: "/keys"}, {Name: "cache", MountPath: "/scratch"}}
	c.EnvFrom = []v1.EnvFromSource{{ConfigMapRef: &v1.ConfigMapEnvSource{LocalObjectReference: config}}, {Prefix: "S_", SecretRef: &v1.SecretEnvSource{LocalObjectReference: secret}}}
	c.Env = []v1.EnvVar{{Name: "A", Value: "explicit"}, {Name: "COPY", ValueFrom: &v1.EnvVarSource{ConfigMapKeyRef: &v1.ConfigMapKeySelector{LocalObjectReference: config, Key: "A"}}}, {Name: "KEY", ValueFrom: &v1.EnvVarSource{SecretKeyRef: &v1.SecretKeySelector{LocalObjectReference: secret, Key: "B"}}}}
	if err := p.CreatePod(ctx, pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	if len(s.Files) != 3 || len(s.Dirs) != 3 || s.Dirs[2] != (podDir{"/scratch", 0777}) || s.Env["A"] != "explicit" || s.Env["S_B"] != "private" || s.Env["KEY"] != "private" || s.Env["COPY"] != "first" || len(s.Env) != 4 {
		t.Fatal("incorrect files, directories or environment")
	}
	checkFile(t, s, "/etc/cfg/raw", "\x00\xff", 0440)
	checkFile(t, s, "/keys/sub/key", "private", 0400)
	cm.Data["A"] = "second"
	if _, err := k.CoreV1().ConfigMaps("team").Update(ctx, cm, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	s = nextSpec(t, ch)
	checkFile(t, s, "/etc/cfg/A", "second", 0440)
	if s.Env["COPY"] != "first" {
		t.Fatal("refresh changed process env")
	}
	sec.Data["B"] = []byte("changed")
	if _, err := k.CoreV1().Secrets("team").Update(ctx, sec, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}
	checkFile(t, nextSpec(t, ch), "/keys/sub/key", "changed", 0400)
	if err := k.CoreV1().Secrets("team").Delete(ctx, sec.Name, metav1.DeleteOptions{}); err != nil {
		t.Fatal(err)
	}
	if len(nextSpec(t, ch).Files) != 2 {
		t.Fatal("optional secret still projected")
	}
}

func TestServiceAccountRotation(t *testing.T) {
	cm := &v1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: "kube-root-ca.crt", Namespace: "team"}, Data: map[string]string{"ca.crt": "CA"}}
	k := fake.NewClientset(cm)
	var count atomic.Int32
	k.PrependReactor("create", "serviceaccounts", func(a kt.Action) (bool, runtime.Object, error) {
		req := a.(kt.CreateAction).GetObject().(*auth.TokenRequest)
		r := req.Spec
		if a.GetNamespace() != "team" || a.GetSubresource() != "token" || r.BoundObjectRef.UID != "abc" || r.BoundObjectRef.Name != "web" || r.Audiences[0] != "api" || *r.ExpirationSeconds != 600 {
			t.Error("incorrect token request")
		}
		ttl := time.Hour
		if count.Add(1) == 1 {
			ttl = time.Second
		}
		req.Status = auth.TokenRequestStatus{Token: fmt.Sprint(count.Load()), ExpirationTimestamp: metav1.NewTime(time.Now().Add(ttl))}
		return true, req, nil
	})
	p, ch := volumeProvider(t, k)
	pod := examplePod()
	pod.Spec.ServiceAccountName = "operator"
	const root = "/var/run/secrets/kubernetes.io/serviceaccount"
	const name = "kube-api-access-xyz"
	pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: name, MountPath: root}}
	pod.Spec.Volumes = []v1.Volume{{Name: name, VolumeSource: v1.VolumeSource{Projected: &v1.ProjectedVolumeSource{Sources: []v1.VolumeProjection{
		{ServiceAccountToken: &v1.ServiceAccountTokenProjection{Audience: "api", ExpirationSeconds: new(int64(600)), Path: "token"}},
		{ConfigMap: &v1.ConfigMapProjection{LocalObjectReference: v1.LocalObjectReference{Name: cm.Name}, Items: []v1.KeyToPath{{Key: "ca.crt", Path: "ca.crt"}}}},
		{DownwardAPI: &v1.DownwardAPIProjection{Items: []v1.DownwardAPIVolumeFile{{Path: "namespace", FieldRef: &v1.ObjectFieldSelector{FieldPath: "metadata.namespace"}}}}},
	}}}}}
	start := time.Now()
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	checkFile(t, s, root+"/token", "1", 0644)
	checkFile(t, s, root+"/namespace", "team", 0644)
	checkFile(t, s, root+"/ca.crt", "CA", 0644)
	checkFile(t, nextSpec(t, ch), root+"/token", "2", 0644)
	if time.Since(start) < 780*time.Millisecond {
		t.Fatal("early token renewal")
	}
	if err := p.DeletePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	if _, ok := p.volumes.active.Load(types.NamespacedName{Namespace: pod.Namespace, Name: pod.Name}); ok {
		t.Fatal("renewal still registered")
	}
}

func TestFieldRefs(t *testing.T) {
	pod := examplePod()
	pod.Status.PodIP = "10.0.0.3"
	pod.Spec.ServiceAccountName = "account"
	pod.Spec.NodeName = "isb"
	pod.Labels = map[string]string{"app": "web"}
	pod.Annotations = map[string]string{"x/y": "ok"}
	for name, want := range map[string]string{"metadata.uid": "abc", "metadata.namespace": "team", "metadata.name": "web", "status.podIP": "10.0.0.3", "spec.nodeName": "isb", "spec.serviceAccountName": "account", "metadata.labels['app']": "web", "metadata.annotations['x/y']": "ok", "metadata.labels": `app="web"`} {
		pod.Spec.Containers[0].Env = []v1.EnvVar{{Name: "FIELD", ValueFrom: &v1.EnvVarSource{FieldRef: &v1.ObjectFieldSelector{FieldPath: name}}}}
		env := map[string]string{}
		if err := (sources{}).resolveEnv(pod, env); err != nil || env["FIELD"] != want {
			t.Error(name)
		}
	}
}
func TestSecretErrorRedacted(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, `{"error":"invalid","message":"private"}`) }))
	defer srv.Close()
	p := provider{client: client{srv.URL + "/", "fake"}}
	err := p.applySpec(t.Context(), examplePod(), spec{Env: map[string]string{"KEY": "private"}})
	if err == nil || strings.Contains(err.Error(), "private") {
		t.Fatal("unsafe apply error")
	}
}

func TestOptionalAndRequiredSources(t *testing.T) {
	p, ch := volumeProvider(t, fake.NewClientset())
	pod := examplePod()
	c := &pod.Spec.Containers[0]
	ref := v1.LocalObjectReference{Name: "missing"}
	c.EnvFrom = []v1.EnvFromSource{{ConfigMapRef: &v1.ConfigMapEnvSource{LocalObjectReference: ref, Optional: new(true)}}}
	c.Env = []v1.EnvVar{{Name: "SKIPPED", ValueFrom: &v1.EnvVarSource{SecretKeyRef: &v1.SecretKeySelector{LocalObjectReference: ref, Key: "key", Optional: new(true)}}}}
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	if len(nextSpec(t, ch).Env) != 0 {
		t.Fatal("optional values included")
	}
	c.Env[0].ValueFrom.SecretKeyRef.Optional = nil
	if err := p.CreatePod(t.Context(), pod); err == nil {
		t.Fatal("accepted missing required secret")
	}
}

func TestExpandCommandAfterDownwardAPI(t *testing.T) {
	p, ch := volumeProvider(t, fake.NewClientset())
	pod := examplePod()
	c := &pod.Spec.Containers[0]
	c.Env = []v1.EnvVar{
		{Name: "POD_NAMESPACE", ValueFrom: &v1.EnvVarSource{FieldRef: &v1.ObjectFieldSelector{FieldPath: "metadata.namespace"}}},
		{Name: "LITERAL", Value: "$(UNKNOWN)"},
	}
	c.Command = []string{"/$(POD_NAMESPACE)/webhook"}
	c.Args = []string{"--dns=webhook.$(POD_NAMESPACE).svc", "$$(POD_NAMESPACE):$(UNKNOWN):$(LITERAL):$"}
	if err := p.CreatePod(t.Context(), pod); err != nil {
		t.Fatal(err)
	}
	s := nextSpec(t, ch)
	if s.Entrypoint[0] != "/team/webhook" || s.Command[0] != "--dns=webhook.team.svc" || s.Command[1] != "$(POD_NAMESPACE):$(UNKNOWN):$(UNKNOWN):$" {
		t.Fatalf("unexpected command %q %q", s.Entrypoint, s.Command)
	}
	if c.Command[0] != "/$(POD_NAMESPACE)/webhook" || c.Args[0] != "--dns=webhook.$(POD_NAMESPACE).svc" {
		t.Fatal("expanded the original pod in place")
	}
}
