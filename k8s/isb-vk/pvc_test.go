package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	v1 "k8s.io/api/core/v1"
	storage "k8s.io/api/storage/v1"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/kubernetes/fake"
	kt "k8s.io/client-go/testing"
	"k8s.io/client-go/tools/record"
)

func testClaim() *v1.PersistentVolumeClaim {
	return &v1.PersistentVolumeClaim{ObjectMeta: metav1.ObjectMeta{Name: "db", Namespace: "team", UID: "uid"}, Spec: v1.PersistentVolumeClaimSpec{
		StorageClassName: new(storageClass), AccessModes: []v1.PersistentVolumeAccessMode{v1.ReadWriteOnce}, Resources: v1.VolumeResourceRequirements{Requests: v1.ResourceList{v1.ResourceStorage: resource.MustParse("2Gi")}},
	}}
}

func TestClaimLifecycle(t *testing.T) {
	ctx := t.Context()
	c := testClaim()
	key := types.NamespacedName{Namespace: c.Namespace, Name: c.Name}
	k := fake.NewClientset(c, &storage.StorageClass{ObjectMeta: metav1.ObjectMeta{Name: storageClass}, Provisioner: driver})
	var creates, deletes atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var args map[string]string
		if err := json.NewDecoder(r.Body).Decode(&args); err != nil || args["name"] != "pvc-uid" {
			t.Error("wrong volume request")
		}
		switch r.URL.Path {
		case "/volume_create":
			if args["size"] != "2147483648" {
				t.Error("wrong size")
			}
			creates.Add(1)
		case "/volume_delete":
			if deletes.Add(1) == 1 {
				fmt.Fprint(w, `{"error":"busy"}`)
				return
			}
		default:
			t.Errorf("unexpected tool %s", r.URL.Path)
		}
		fmt.Fprint(w, `{"result":{}}`)
	}))
	defer server.Close()
	p := provisioner{k, client{server.URL + "/", "fake"}, record.NewFakeRecorder(5)}
	check := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	check(p.provision(ctx, key))
	check(p.provision(ctx, key))
	pvs := k.CoreV1().PersistentVolumes()
	claims := k.CoreV1().PersistentVolumeClaims(c.Namespace)
	pv, err := pvs.Get(ctx, "pvc-uid", metav1.GetOptions{})
	check(err)
	if creates.Load() != 1 || !ownedPV(pv) || pv.Spec.ClaimRef.UID != c.UID || pv.Spec.Capacity.Storage().Value() != 2147483648 || pv.Spec.PersistentVolumeReclaimPolicy != v1.PersistentVolumeReclaimDelete {
		t.Fatal("invalid prebinding")
	}
	c, err = claims.Get(ctx, c.Name, metav1.GetOptions{})
	check(err)
	if slices.Contains(c.Finalizers, provisioning) {
		t.Fatal("stale claim finalizer")
	}
	pod := examplePod()
	pod.Spec.Volumes = []v1.Volume{{Name: "data", VolumeSource: v1.VolumeSource{PersistentVolumeClaim: &v1.PersistentVolumeClaimVolumeSource{ClaimName: c.Name}}}}
	pod.Spec.Containers[0].VolumeMounts = []v1.VolumeMount{{Name: "data", MountPath: "/data"}}
	v := projection{sources: sources{kube: k}, pod: pod}
	var s spec
	if v.render(ctx, &s) == nil {
		t.Fatal("unbound claim mounted")
	}
	// Stand in for the Kubernetes PV controller.
	pv.Status.Phase = v1.VolumeBound
	pv, err = pvs.Update(ctx, pv, metav1.UpdateOptions{})
	check(err)
	c.Spec.VolumeName = pv.Name
	c.Status.Phase = v1.ClaimBound
	c, err = claims.Update(ctx, c, metav1.UpdateOptions{})
	check(err)
	check(p.provision(ctx, key))
	pod.Spec.SecurityContext = &v1.PodSecurityContext{FSGroup: new(int64(26))}
	for _, flags := range [][2]bool{{false, false}, {true, false}, {false, true}} {
		pod.Spec.Volumes[0].PersistentVolumeClaim.ReadOnly = flags[0]
		pod.Spec.Containers[0].VolumeMounts[0].ReadOnly = flags[1]
		check(v.render(ctx, &s))
		want := podVolume{Name: "pvc-uid", Path: "/data", ReadOnly: flags[0] || flags[1]}
		if !want.ReadOnly {
			want.FSGroup = pod.Spec.SecurityContext.FSGroup
		}
		if !slices.Equal(s.Volumes, []podVolume{want}) || len(s.Dirs) > 0 {
			t.Fatal("wrong mount")
		}
	}
	c.UID = "recreated"
	_, err = claims.Update(ctx, c, metav1.UpdateOptions{})
	check(err)
	if v.render(ctx, &s) == nil {
		t.Fatal("stale binding accepted")
	}
	check(claims.Delete(ctx, c.Name, metav1.DeleteOptions{}))
	pv.Status.Phase = v1.VolumeReleased
	pv.Spec.PersistentVolumeReclaimPolicy = v1.PersistentVolumeReclaimRetain
	pv, err = pvs.Update(ctx, pv, metav1.UpdateOptions{})
	check(err)
	check(p.reclaim(ctx, pv.Name))
	if deletes.Load() != 0 {
		t.Fatal("retained disk deleted")
	}
	pv.Spec.PersistentVolumeReclaimPolicy = v1.PersistentVolumeReclaimDelete
	pv, err = pvs.Update(ctx, pv, metav1.UpdateOptions{})
	check(err)
	// Fake clients skip finalization. Simulate the API server marking the
	// object for deletion and keeping it until the finalizer is gone.
	marked := false
	k.PrependReactor("delete", "persistentvolumes", func(a kt.Action) (bool, runtime.Object, error) { marked = true; return true, nil, nil })
	check(p.reclaim(ctx, pv.Name))
	if !marked || deletes.Load() != 0 {
		t.Fatal("expected protected PV deletion")
	}
	pv.DeletionTimestamp = new(metav1.Now())
	pv, err = pvs.Update(ctx, pv, metav1.UpdateOptions{})
	check(err)
	if p.reclaim(ctx, pv.Name) == nil {
		t.Fatal("busy disk was not retried")
	}
	check(p.reclaim(ctx, pv.Name))
	check(p.reclaim(ctx, pv.Name))
	pv, err = pvs.Get(ctx, pv.Name, metav1.GetOptions{})
	check(err)
	if slices.Contains(pv.Finalizers, reclaiming) || deletes.Load() != 2 {
		t.Fatal("failed finalization")
	}
}

func TestClaimModes(t *testing.T) {
	c := testClaim()
	for _, mode := range []v1.PersistentVolumeAccessMode{v1.ReadWriteOncePod, v1.ReadWriteOnce} {
		c.Spec.AccessModes = []v1.PersistentVolumeAccessMode{mode}
		if err := validateClaim(c); err != nil {
			t.Fatal(err)
		}
	}
	c.Spec.AccessModes = []v1.PersistentVolumeAccessMode{v1.ReadWriteMany}
	events := record.NewFakeRecorder(1)
	p := provisioner{kube: fake.NewClientset(c), events: events}
	if err := p.provision(t.Context(), types.NamespacedName{Namespace: c.Namespace, Name: c.Name}); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-events.Events:
		if !strings.Contains(event, "ProvisioningFailed") || !strings.Contains(event, "ReadWriteMany") {
			t.Fatal(event)
		}
	default:
		t.Fatal("missing rejection event")
	}
}

// A restart between volume_create and PV creation must not strand a disk
// when the owner has already deleted the claim.
func TestWatchCancelledClaim(t *testing.T) {
	c := testClaim()
	c.Finalizers = []string{provisioning}
	c.DeletionTimestamp = new(metav1.Now())
	k := fake.NewClientset(c)
	removed := make(chan struct{}, 1)
	k.PrependReactor("update", "persistentvolumeclaims", func(a kt.Action) (bool, runtime.Object, error) {
		claim := a.(kt.UpdateAction).GetObject().(*v1.PersistentVolumeClaim)
		if !slices.Contains(claim.Finalizers, provisioning) {
			removed <- struct{}{}
		}
		return false, nil, nil
	})
	var deleted atomic.Bool
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/volume_delete" {
			t.Errorf("unexpected tool %s", r.URL.Path)
		}
		deleted.Store(true)
		fmt.Fprint(w, `{"error":"not_found"}`)
	}))
	defer server.Close()
	p := provisioner{k, client{server.URL + "/", "fake"}, record.NewFakeRecorder(1)}
	if err := p.start(t.Context()); err != nil {
		t.Fatal(err)
	}
	select {
	case <-removed:
		if !deleted.Load() {
			t.Fatal("claim finalized before cleanup")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("did not process cancelled claim")
	}
}
