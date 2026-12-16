package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"path"
	"slices"
	"strconv"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	v1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/cache"
	"k8s.io/client-go/tools/record"
	"k8s.io/client-go/util/workqueue"
)

const (
	storageClass  = "isb"
	driver        = "volume.isb.dev"
	provisionedBy = "pv.kubernetes.io/provisioned-by"
	provisioning  = driver + "/provisioning"
	reclaiming    = driver + "/reclaim"
)

type podVolume struct {
	Name     string `json:"name"`
	Path     string `json:"path"`
	ReadOnly bool   `json:"read_only,omitempty"`
	FSGroup  *int64 `json:"fs_group,omitempty"`
}

// A PVC name can be reused. Verify both binding directions and the immutable
// handle before passing any volume name to the org API.
func ownedPV(pv *v1.PersistentVolume) bool {
	ref, csi := pv.Spec.ClaimRef, pv.Spec.CSI
	return pv.Spec.StorageClassName == storageClass && pv.Annotations[provisionedBy] == driver &&
		ref != nil && ref.UID != "" && pv.Name == "pvc-"+string(ref.UID) && csi != nil && csi.Driver == driver && csi.VolumeHandle == pv.Name
}

func (v *projection) mountClaim(ctx context.Context, claim *v1.PersistentVolumeClaimVolumeSource, m v1.VolumeMount) (podVolume, error) {
	ns := v.pod.Namespace
	c, err := v.kube.CoreV1().PersistentVolumeClaims(ns).Get(ctx, claim.ClaimName, metav1.GetOptions{})
	if err != nil || c.Status.Phase != v1.ClaimBound || c.Spec.VolumeName == "" || c.Spec.StorageClassName == nil || *c.Spec.StorageClassName != storageClass {
		return podVolume{}, fmt.Errorf("claim %s/%s is not bound to isb", ns, claim.ClaimName)
	}
	pv, err := v.kube.CoreV1().PersistentVolumes().Get(ctx, c.Spec.VolumeName, metav1.GetOptions{})
	if err != nil || !ownedPV(pv) || pv.Status.Phase != v1.VolumeBound || pv.Spec.ClaimRef.Namespace != ns || pv.Spec.ClaimRef.Name != c.Name || pv.Spec.ClaimRef.UID != c.UID {
		return podVolume{}, fmt.Errorf("no matching isb volume for claim %s/%s", ns, c.Name)
	}
	mount := podVolume{Name: pv.Name, Path: path.Clean(m.MountPath), ReadOnly: m.ReadOnly || claim.ReadOnly || pv.Spec.CSI.ReadOnly}
	if sc := v.pod.Spec.SecurityContext; sc != nil && !mount.ReadOnly {
		mount.FSGroup = sc.FSGroup
	}
	return mount, nil
}

type provisioner struct {
	kube   kubernetes.Interface
	isb    client
	events record.EventRecorder
}

// One worker serializes claim creation and reclamation. Re-read from the
// API on each retry, including after an ambiguous create or delete timeout.
func (p provisioner) start(ctx context.Context) error {
	q := workqueue.NewTypedRateLimitingQueue(workqueue.DefaultTypedControllerRateLimiter[types.NamespacedName]())
	context.AfterFunc(ctx, q.ShutDown)
	factory := informers.NewSharedInformerFactory(p.kube, 0)
	enqueue := func(obj any) {
		meta := obj.(metav1.Object)
		q.Add(types.NamespacedName{Namespace: meta.GetNamespace(), Name: meta.GetName()})
	}
	for _, inf := range []cache.SharedIndexInformer{factory.Core().V1().PersistentVolumeClaims().Informer(), factory.Core().V1().PersistentVolumes().Informer()} {
		if _, err := inf.AddEventHandler(cache.ResourceEventHandlerFuncs{AddFunc: enqueue, UpdateFunc: func(_, obj any) { enqueue(obj) }}); err != nil {
			return err
		}
	}
	factory.Start(ctx.Done())
	go func() {
		for {
			key, done := q.Get()
			if done {
				return
			}
			var err error
			if key.Namespace == "" {
				err = p.reclaim(ctx, key.Name)
			} else {
				err = p.provision(ctx, key)
			}
			if err != nil {
				log.Printf("storage %s: %v", key, err)
				q.AddRateLimited(key)
			} else {
				q.Forget(key)
			}
			q.Done(key)
		}
	}()
	return nil
}

func validateClaim(c *v1.PersistentVolumeClaim) error {
	s := c.Spec
	if s.VolumeMode != nil && *s.VolumeMode != v1.PersistentVolumeFilesystem || s.DataSource != nil || s.DataSourceRef != nil || s.Selector != nil || s.VolumeAttributesClassName != nil {
		return errors.New("isb supports fresh filesystem claims without selectors or volume attributes")
	}
	if len(s.AccessModes) == 0 || s.Resources.Requests.Storage().Sign() <= 0 {
		return errors.New("storage and access mode required")
	}
	for _, mode := range s.AccessModes {
		switch mode {
		case v1.ReadWriteOnce:
		case v1.ReadWriteMany:
			return errors.New("ReadWriteMany is unavailable because restricted instances have separate ID maps")
		case v1.ReadWriteOncePod:
			if len(s.AccessModes) != 1 {
				return errors.New("ReadWriteOncePod must be used alone")
			}
		default:
			return fmt.Errorf("unsupported access mode %s", mode)
		}
	}
	return nil
}

func (p provisioner) deleteDisk(ctx context.Context, name string) error {
	err := p.isb.call(ctx, "volume_delete", map[string]string{"name": name}, nil)
	if errdefs.IsNotFound(err) {
		return nil
	}
	return err
}

func (p provisioner) provision(ctx context.Context, key types.NamespacedName) error {
	claims := p.kube.CoreV1().PersistentVolumeClaims(key.Namespace)
	c, err := claims.Get(ctx, key.Name, metav1.GetOptions{})
	if apierrors.IsNotFound(err) {
		return nil
	}
	if err != nil {
		return err
	}
	pending := slices.Contains(c.Finalizers, provisioning)
	if c.Spec.StorageClassName == nil || *c.Spec.StorageClassName != storageClass || c.UID == "" {
		return nil
	}
	name := "pvc-" + string(c.UID)
	pvs := p.kube.CoreV1().PersistentVolumes()
	finish := func() error {
		if !pending {
			return nil
		}
		c.Finalizers = slices.DeleteFunc(c.Finalizers, func(f string) bool { return f == provisioning })
		_, err := claims.Update(ctx, c, metav1.UpdateOptions{})
		return err
	}
	if c.DeletionTimestamp != nil || c.Spec.VolumeName != "" || c.Status.Phase == v1.ClaimBound {
		if !pending {
			return nil
		}
		// A deleted claim may have lost the race with PV creation. Only the
		// PV controller owns reclamation once the PV exists.
		_, err = pvs.Get(ctx, name, metav1.GetOptions{})
		if apierrors.IsNotFound(err) && c.Spec.VolumeName != name {
			err = p.deleteDisk(ctx, name)
		}
		if err != nil && !apierrors.IsNotFound(err) {
			return err
		}
		return finish()
	}
	if err = validateClaim(c); err != nil {
		p.events.Event(c, v1.EventTypeWarning, "ProvisioningFailed", err.Error())
		return nil
	}
	class, err := p.kube.StorageV1().StorageClasses().Get(ctx, storageClass, metav1.GetOptions{})
	if err != nil {
		return err
	}
	if class.Provisioner != driver {
		return nil
	}
	if _, err = pvs.Get(ctx, name, metav1.GetOptions{}); err == nil {
		return finish()
	} else if !apierrors.IsNotFound(err) {
		return err
	}
	// Persist intent before creating storage so cancellation or a crash
	// between the two creates cannot orphan a disk.
	if !pending {
		c.Finalizers = append(c.Finalizers, provisioning)
		c, err = claims.Update(ctx, c, metav1.UpdateOptions{})
		if err != nil {
			return err
		}
		pending = true
	}
	size := c.Spec.Resources.Requests.Storage()
	if err = p.isb.call(ctx, "volume_create", map[string]string{"name": name, "size": strconv.FormatInt(size.Value(), 10)}, nil); err != nil {
		p.events.Event(c, v1.EventTypeWarning, "ProvisioningFailed", "isb could not create the named volume")
		return err
	}
	policy := v1.PersistentVolumeReclaimDelete
	if class.ReclaimPolicy != nil {
		policy = *class.ReclaimPolicy
	}
	pv := &v1.PersistentVolume{ObjectMeta: metav1.ObjectMeta{Name: name, Annotations: map[string]string{provisionedBy: driver}, Finalizers: []string{reclaiming}}, Spec: v1.PersistentVolumeSpec{
		StorageClassName: storageClass, PersistentVolumeReclaimPolicy: policy,
		ClaimRef: &v1.ObjectReference{APIVersion: "v1", Kind: "PersistentVolumeClaim", Namespace: c.Namespace, Name: c.Name, UID: c.UID},
		Capacity: v1.ResourceList{v1.ResourceStorage: *size}, AccessModes: c.Spec.AccessModes, VolumeMode: c.Spec.VolumeMode,
		PersistentVolumeSource: v1.PersistentVolumeSource{CSI: &v1.CSIPersistentVolumeSource{Driver: driver, VolumeHandle: name}},
	}}
	// Kubernetes' PV controller completes the binding and sets both statuses.
	if _, err = pvs.Create(ctx, pv, metav1.CreateOptions{}); err != nil {
		return err
	}
	return finish()
}

func (p provisioner) reclaim(ctx context.Context, name string) error {
	pvs := p.kube.CoreV1().PersistentVolumes()
	pv, err := pvs.Get(ctx, name, metav1.GetOptions{})
	if apierrors.IsNotFound(err) {
		return nil
	}
	if err != nil {
		return err
	}
	if !slices.Contains(pv.Finalizers, reclaiming) {
		return nil
	}
	if pv.Spec.PersistentVolumeReclaimPolicy == v1.PersistentVolumeReclaimDelete {
		if !ownedPV(pv) {
			return nil
		}
		// Mark the PV for deletion before destroying storage. The precondition
		// protects a concurrent policy edit, the finalizer protects failed deletes.
		if pv.DeletionTimestamp == nil {
			if pv.Status.Phase != v1.VolumeReleased {
				return nil
			}
			err = pvs.Delete(ctx, name, metav1.DeleteOptions{Preconditions: &metav1.Preconditions{UID: &pv.UID, ResourceVersion: &pv.ResourceVersion}})
			if apierrors.IsNotFound(err) {
				return nil
			}
			return err
		}
		if pv.Status.Phase != v1.VolumeReleased {
			ref := pv.Spec.ClaimRef
			c, err := p.kube.CoreV1().PersistentVolumeClaims(ref.Namespace).Get(ctx, ref.Name, metav1.GetOptions{})
			if err != nil && !apierrors.IsNotFound(err) {
				return err
			}
			if err == nil && c.UID == ref.UID {
				return errors.New("claim still exists")
			}
		}
		if err = p.deleteDisk(ctx, name); err != nil {
			return err
		}
	} else if pv.DeletionTimestamp == nil {
		return nil
	}
	pv.Finalizers = slices.DeleteFunc(pv.Finalizers, func(f string) bool { return f == reclaiming })
	_, err = pvs.Update(ctx, pv, metav1.UpdateOptions{})
	return err
}
