package main

import (
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"maps"
	"path"
	"slices"
	"strconv"
	"strings"
	"time"

	auth "k8s.io/api/authentication/v1"
	v1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	core "k8s.io/client-go/kubernetes/typed/core/v1"
	listers "k8s.io/client-go/listers/core/v1"
)

type podDir struct {
	Path string `json:"path"`
	Mode int32  `json:"mode"`
}
type podFile struct {
	podDir
	Content string `json:"content_b64"`
}

type sources struct {
	kube     kubernetes.Interface
	configs  listers.ConfigMapLister
	secrets  listers.SecretLister
	accounts core.ServiceAccountsGetter
}

type sourceKey struct {
	secret bool
	name   string
}

func optional(b *bool) bool { return b != nil && *b }

// BinaryData is available to volumes only. Never include API response bodies
// or values in errors returned to VK, which may publish them as events.
func (src sources) data(ns string, key sourceKey, opt *bool, binary bool) (map[string]string, error) {
	values := map[string]string{}
	var err error
	if key.secret {
		var obj *v1.Secret
		obj, err = src.secrets.Secrets(ns).Get(key.name)
		if err == nil {
			for k, v := range obj.Data {
				values[k] = string(v)
			}
		}
	} else {
		var obj *v1.ConfigMap
		obj, err = src.configs.ConfigMaps(ns).Get(key.name)
		if err == nil {
			maps.Copy(values, obj.Data)
			if binary {
				for k, v := range obj.BinaryData {
					values[k] = string(v)
				}
			}
		}
	}
	if err != nil && !(optional(opt) && apierrors.IsNotFound(err)) {
		return nil, fmt.Errorf("cannot load pod source %q", key.name)
	}
	return values, nil
}

func field(p *v1.Pod, name string) (string, error) {
	switch name {
	case "metadata.name":
		return p.Name, nil
	case "metadata.namespace":
		return p.Namespace, nil
	case "metadata.uid":
		return string(p.UID), nil
	case "status.podIP":
		return p.Status.PodIP, nil
	case "spec.nodeName":
		return p.Spec.NodeName, nil
	case "spec.serviceAccountName":
		return p.Spec.ServiceAccountName, nil
	}
	for prefix, values := range map[string]map[string]string{"metadata.labels": p.Labels, "metadata.annotations": p.Annotations} {
		if name == prefix {
			var lines []string
			for _, k := range slices.Sorted(maps.Keys(values)) {
				lines = append(lines, k+"="+strconv.Quote(values[k]))
			}
			return strings.Join(lines, "\n"), nil
		}
		if k, ok := strings.CutPrefix(name, prefix+"['"); ok && strings.HasSuffix(k, "']") {
			return values[strings.TrimSuffix(k, "']")], nil
		}
	}
	return "", fmt.Errorf("unsupported fieldRef %q", name)
}

func (src sources) resolveEnv(p *v1.Pod, env map[string]string) error {
	c := p.Spec.Containers[0]
	for _, from := range c.EnvFrom {
		var key sourceKey
		var opt *bool
		if r := from.ConfigMapRef; r != nil {
			key.name, opt = r.Name, r.Optional
		} else if r := from.SecretRef; r != nil {
			key, opt = sourceKey{true, r.Name}, r.Optional
		} else {
			return errors.New("unsupported envFrom source")
		}
		data, err := src.data(p.Namespace, key, opt, false)
		if err != nil {
			return err
		}
		for k, v := range data {
			env[from.Prefix+k] = v
		}
	}
	for _, e := range c.Env {
		r := e.ValueFrom
		if r == nil {
			env[e.Name] = e.Value
			continue
		}
		if r.FieldRef != nil {
			v, err := field(p, r.FieldRef.FieldPath)
			if err != nil {
				return err
			}
			env[e.Name] = v
			continue
		}
		var key sourceKey
		var item string
		var opt *bool
		if ref := r.SecretKeyRef; ref != nil {
			key, item, opt = sourceKey{true, ref.Name}, ref.Key, ref.Optional
		} else if ref := r.ConfigMapKeyRef; ref != nil {
			key.name, item, opt = ref.Name, ref.Key, ref.Optional
		} else {
			return errors.New("unsupported valueFrom source")
		}
		data, err := src.data(p.Namespace, key, opt, false)
		if err != nil {
			return err
		}
		v, found := data[item]
		if !found {
			if optional(opt) {
				continue
			}
			return fmt.Errorf("missing key %q in %q", item, key.name)
		}
		env[e.Name] = v
	}
	return nil
}

type tokenKey struct {
	audience string
	seconds  int64
}
type token struct {
	value   string
	refresh time.Time
}
type projection struct {
	vm bool
	sources
	pod    *v1.Pod
	tokens map[tokenKey]token
	files  map[string]podFile
}

func (v *projection) request(ctx context.Context, t *v1.ServiceAccountTokenProjection) (string, error) {
	seconds := int64(3600)
	if t.ExpirationSeconds != nil {
		seconds = *t.ExpirationSeconds
	}
	key := tokenKey{t.Audience, seconds}
	now := time.Now()
	if cached := v.tokens[key]; now.Before(cached.refresh) {
		return cached.value, nil
	}
	p := v.pod
	req := &auth.TokenRequest{Spec: auth.TokenRequestSpec{ExpirationSeconds: &seconds, BoundObjectRef: &auth.BoundObjectReference{APIVersion: "v1", Kind: "Pod", Name: p.Name, UID: p.UID}}}
	if t.Audience != "" {
		req.Spec.Audiences = []string{t.Audience}
	}
	sa := p.Spec.ServiceAccountName
	if sa == "" {
		sa = "default"
	}
	result, err := v.accounts.ServiceAccounts(p.Namespace).CreateToken(ctx, sa, req, metav1.CreateOptions{})
	if err != nil || result == nil || result.Status.Token == "" || !result.Status.ExpirationTimestamp.After(now) {
		return "", errors.New("cannot obtain pod ServiceAccount token")
	}
	lifetime := min(result.Status.ExpirationTimestamp.Sub(now), time.Duration(key.seconds)*time.Second)
	v.tokens[key] = token{result.Status.Token, now.Add(lifetime * 4 / 5)}
	return result.Status.Token, nil
}

// Normalize direct and projected sources so they share key and mode rules.
func projected(vol v1.Volume) ([]v1.VolumeProjection, *int32, error) {
	switch {
	case vol.ConfigMap != nil:
		c := vol.ConfigMap
		return []v1.VolumeProjection{{ConfigMap: &v1.ConfigMapProjection{LocalObjectReference: c.LocalObjectReference, Items: c.Items, Optional: c.Optional}}}, c.DefaultMode, nil
	case vol.Secret != nil:
		s := vol.Secret
		return []v1.VolumeProjection{{Secret: &v1.SecretProjection{LocalObjectReference: v1.LocalObjectReference{Name: s.SecretName}, Items: s.Items, Optional: s.Optional}}}, s.DefaultMode, nil
	case vol.Projected != nil:
		return vol.Projected.Sources, vol.Projected.DefaultMode, nil
	case vol.EmptyDir != nil, vol.PersistentVolumeClaim != nil:
		return nil, nil, nil
	default:
		return nil, nil, fmt.Errorf("isb does not support volume %q (including hostPath)", vol.Name)
	}
}

func validateVolumes(p *v1.Pod, vm bool) error {
	for _, vol := range p.Spec.Volumes {
		list, _, err := projected(vol)
		if err != nil {
			return err
		}
		for _, item := range list {
			switch {
			case item.ConfigMap != nil, item.Secret != nil, item.ServiceAccountToken != nil:
			case item.DownwardAPI != nil:
				for _, f := range item.DownwardAPI.Items {
					if f.FieldRef == nil {
						return errors.New("unsupported downwardAPI resourceFieldRef")
					}
					if _, err := field(p, f.FieldRef.FieldPath); err != nil {
						return err
					}
				}
			default:
				return fmt.Errorf("unsupported projection in volume %q", vol.Name)
			}
		}
	}
	for _, m := range p.Spec.Containers[0].VolumeMounts {
		if m.SubPath != "" {
			projectedFile := slices.ContainsFunc(p.Spec.Volumes, func(vol v1.Volume) bool {
				return vol.Name == m.Name && (vol.ConfigMap != nil || vol.Secret != nil)
			})
			if !vm || !projectedFile || path.IsAbs(m.SubPath) || path.Clean(m.SubPath) != m.SubPath || m.SubPath == "." || slices.Contains(strings.Split(m.SubPath, "/"), "..") {
				return fmt.Errorf("unsupported subPath for volume %q", m.Name)
			}
		}
		if m.SubPathExpr != "" || !path.IsAbs(m.MountPath) || path.Clean(m.MountPath) == "/" {
			return fmt.Errorf("unsupported mount for volume %q", m.Name)
		}
	}
	return nil
}

func (v *projection) render(ctx context.Context, s *spec) error {
	if len(s.Containers) > 0 {
		return v.renderMulti(ctx, s)
	}
	v.files = map[string]podFile{}
	s.Files = nil
	s.EmptyDirs = nil
	s.Dirs = nil
	s.Volumes = nil
	for _, m := range v.pod.Spec.Containers[0].VolumeMounts {
		for _, vol := range v.pod.Spec.Volumes {
			if vol.Name != m.Name {
				continue
			}
			if claim := vol.PersistentVolumeClaim; claim != nil {
				mount, err := v.mountClaim(ctx, claim, m)
				if err != nil {
					return err
				}
				s.Volumes = append(s.Volumes, mount)
				continue
			}
			list, mode, err := projected(vol)
			if err != nil {
				return err
			}
			dir := podDir{path.Clean(m.MountPath), 0755}
			if vol.EmptyDir != nil {
				// Incus supplies a private tmpfs here at boot. Never project files
				// into /dev or mount a persistent disk over shared memory.
				if !v.vm && dir.Path == "/dev/shm" && vol.EmptyDir.Medium == v1.StorageMediumMemory && vol.EmptyDir.SizeLimit == nil && !m.ReadOnly {
					continue
				}
				if v.vm || sharedEmptyDir(v.pod, vol.Name) {
					s.EmptyDirs = append(s.EmptyDirs, podVolume{Name: vol.Name, Path: dir.Path, ReadOnly: m.ReadOnly})
					continue
				}
				dir.Mode = 0777
			}
			s.Dirs = append(s.Dirs, dir)
			if m.SubPath != "" {
				// Resolve the selected key in isolation so sibling keys never reach the guest.
				selected := *v
				selected.files = map[string]podFile{}
				for _, item := range list {
					if err := selected.write(ctx, "/", mode, item); err != nil {
						return err
					}
				}
				f, ok := selected.files["/"+m.SubPath]
				if !ok {
					return fmt.Errorf("missing projected file %q in volume %q", m.SubPath, vol.Name)
				}
				f.Path = dir.Path
				v.files[dir.Path] = f
				continue
			}
			for _, item := range list {
				if err := v.write(ctx, dir.Path, mode, item); err != nil {
					return err
				}
			}
		}
	}
	for _, k := range slices.Sorted(maps.Keys(v.files)) {
		s.Files = append(s.Files, v.files[k])
	}
	return v.renderInit(ctx, s)
}

func (v *projection) write(ctx context.Context, root string, def *int32, item v1.VolumeProjection) error {
	add := func(name, value string, override *int32) error {
		if name == "" || path.IsAbs(name) || path.Clean(name) == "." || slices.Contains(strings.Split(name, "/"), "..") {
			return errors.New("invalid projected file path")
		}
		mode := int32(0644)
		if def != nil {
			mode = *def
		}
		if override != nil {
			mode = *override
		}
		dest := path.Join(root, name)
		v.files[dest] = podFile{podDir{dest, mode}, base64.StdEncoding.EncodeToString([]byte(value))}
		return nil
	}
	if t := item.ServiceAccountToken; t != nil {
		value, err := v.request(ctx, t)
		if err != nil {
			return err
		}
		return add(t.Path, value, nil)
	}
	if d := item.DownwardAPI; d != nil {
		for _, f := range d.Items {
			value, err := field(v.pod, f.FieldRef.FieldPath)
			if err != nil {
				return err
			}
			if err = add(f.Path, value, f.Mode); err != nil {
				return err
			}
		}
		return nil
	}
	var key sourceKey
	var items []v1.KeyToPath
	var opt *bool
	if r := item.ConfigMap; r != nil {
		key.name, items, opt = r.Name, r.Items, r.Optional
	} else if r := item.Secret; r != nil {
		key, items, opt = sourceKey{true, r.Name}, r.Items, r.Optional
	} else {
		return errors.New("unsupported volume projection")
	}
	data, err := v.data(v.pod.Namespace, key, opt, true)
	if err != nil {
		return err
	}
	if len(items) == 0 {
		for k, value := range data {
			if err := add(k, value, nil); err != nil {
				return err
			}
		}
		return nil
	}
	for _, f := range items {
		value, ok := data[f.Key]
		if !ok {
			if optional(opt) {
				continue
			}
			return fmt.Errorf("missing key %q in %q", f.Key, key.name)
		}
		if err := add(f.Path, value, f.Mode); err != nil {
			return err
		}
	}
	return nil
}
