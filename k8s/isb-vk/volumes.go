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
	if err != nil || result.Status.Token == "" || !result.Status.ExpirationTimestamp.After(now) {
		return "", errors.New("cannot obtain pod ServiceAccount token")
	}
	lifetime := min(result.Status.ExpirationTimestamp.Sub(now), time.Duration(key.seconds)*time.Second)
	v.tokens[key] = token{result.Status.Token, now.Add(lifetime * 4 / 5)}
	return result.Status.Token, nil
}
