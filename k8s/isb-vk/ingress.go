package main

import (
	"context"
	"errors"
	"fmt"
	"net/netip"
	"reflect"
	"slices"
	"strings"

	v1 "k8s.io/api/core/v1"
	networking "k8s.io/api/networking/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/record"
)

const controller = "isb.dev/ingress"

func ensureIngressClass(ctx context.Context, k kubernetes.Interface) error {
	classes := k.NetworkingV1().IngressClasses()
	cls, err := classes.Get(ctx, "isb", metav1.GetOptions{})
	if apierrors.IsNotFound(err) {
		cls, err = classes.Create(ctx, &networking.IngressClass{ObjectMeta: metav1.ObjectMeta{Name: "isb"}, Spec: networking.IngressClassSpec{Controller: controller}}, metav1.CreateOptions{})
		if apierrors.IsAlreadyExists(err) {
			cls, err = classes.Get(ctx, "isb", metav1.GetOptions{})
		}
	}
	if err != nil {
		return err
	}
	if cls.Spec.Controller != controller {
		return fmt.Errorf("IngressClass isb belongs to %s", cls.Spec.Controller)
	}
	return nil
}

type publishedPort struct {
	ID   string `json:"id"`
	IP   string `json:"ip"`
	Port int32  `json:"port"`
}
type ingressPath struct {
	publishedPort
	Host string              `json:"host"`
	Path string              `json:"path"`
	Type networking.PathType `json:"path_type"`
	TLS  bool                `json:"tls"`
}
type exposure struct {
	Routes []ingressPath   `json:"routes"`
	Ports  []publishedPort `json:"ports"`
}

func validIP(s *v1.Service) bool {
	if s == nil || s.Spec.Type == v1.ServiceTypeExternalName {
		return false
	}
	ip, err := netip.ParseAddr(s.Spec.ClusterIP)
	return err == nil && ip.Is4()
}
func backendPort(s *v1.Service, b networking.ServiceBackendPort) int32 {
	if !validIP(s) {
		return 0
	}
	for _, p := range s.Spec.Ports {
		if (p.Protocol == "" || p.Protocol == v1.ProtocolTCP) && ((b.Name != "" && b.Name == p.Name) || (b.Number != 0 && b.Number == p.Port)) {
			return p.Port
		}
	}
	return 0
}
func paths(i *networking.Ingress, id string, services map[string]*v1.Service) ([]ingressPath, error) {
	if i.Spec.DefaultBackend != nil || len(i.Spec.Rules) == 0 {
		return nil, errors.New("use explicit host and path rules without a default backend")
	}
	var routes []ingressPath
	for _, rule := range i.Spec.Rules {
		if rule.Host == "" || rule.HTTP == nil || len(rule.HTTP.Paths) == 0 {
			return nil, errors.New("each host needs HTTP paths")
		}
		tls := false
		for _, t := range i.Spec.TLS {
			if len(t.Hosts) == 0 || slices.Contains(t.Hosts, rule.Host) {
				tls = true
			}
		}
		for _, p := range rule.HTTP.Paths {
			b := p.Backend.Service
			if b == nil {
				return nil, errors.New("only Service backends are supported")
			}
			s := services[i.Namespace+"/"+b.Name]
			port := backendPort(s, b.Port)
			if port == 0 {
				return nil, fmt.Errorf("no matching IPv4 TCP port on Service %s", b.Name)
			}
			typ := networking.PathTypePrefix
			if p.PathType != nil && *p.PathType != networking.PathTypeImplementationSpecific {
				typ = *p.PathType
			}
			path := p.Path
			if path == "" {
				path = "/"
			}
			routes = append(routes, ingressPath{publishedPort{id, s.Spec.ClusterIP, port}, rule.Host, path, typ, tls})
		}
	}
	return routes, nil
}

// Use the same synchronized Service view as service_vip_set. Status-only
// updates trigger a replay but never another status write.
func publishExposure(ctx context.Context, k kubernetes.Interface, c client, events record.EventRecorder, objects, ingresses []any) error {
	req := exposure{[]ingressPath{}, []publishedPort{}}
	services := map[string]*v1.Service{}
	lbs := map[string]*v1.Service{}
	managed := map[string]*networking.Ingress{}
	refused := map[string]string{}
	for _, obj := range objects {
		s := obj.(*v1.Service)
		key := s.Namespace + "/" + s.Name
		services[key] = s
		if s.Spec.Type == v1.ServiceTypeNodePort {
			events.Event(s, v1.EventTypeWarning, "UnsupportedNodePort", "isb supports ClusterIP and LoadBalancer, with no NodePort listener")
		}
		if s.Spec.Type != v1.ServiceTypeLoadBalancer || (s.Spec.LoadBalancerClass != nil && *s.Spec.LoadBalancerClass != "isb") {
			continue
		}
		id := "Service/" + key
		lbs[id] = s
		if !validIP(s) || len(s.Spec.Ports) == 0 || len(s.Spec.LoadBalancerSourceRanges) > 0 || slices.ContainsFunc(s.Spec.Ports, func(p v1.ServicePort) bool { return p.Protocol != "" && p.Protocol != v1.ProtocolTCP }) {
			refused[id] = "LoadBalancer requires IPv4 TCP ports without source ranges"
			continue
		}
		for _, p := range s.Spec.Ports {
			req.Ports = append(req.Ports, publishedPort{id, s.Spec.ClusterIP, p.Port})
		}
	}
	// A collision has the same winner on every informer replay.
	slices.SortFunc(req.Ports, func(a, b publishedPort) int { return strings.Compare(a.ID, b.ID) })
	for _, obj := range ingresses {
		i := obj.(*networking.Ingress)
		if i.Spec.IngressClassName == nil || *i.Spec.IngressClassName != "isb" {
			continue
		}
		id := "Ingress/" + i.Namespace + "/" + i.Name
		managed[id] = i
		for _, t := range i.Spec.TLS {
			if t.SecretName != "" {
				events.Event(i, v1.EventTypeWarning, "IgnoredTLSSecret", "Cloudflare or Caddy terminates TLS. isb ignores TLS Secrets.")
				break
			}
		}
		routes, err := paths(i, id, services)
		if err != nil {
			refused[id] = err.Error()
			continue
		}
		req.Routes = append(req.Routes, routes...)
	}
	var result struct {
		IP     string
		Errors map[string]string
	}
	if err := c.call(ctx, "ingress_set", req, &result); err != nil {
		return err
	}
	for id, msg := range result.Errors {
		refused[id] = msg
	}
	var errs []error
	for id, s := range lbs {
		var want []v1.LoadBalancerIngress
		if msg := refused[id]; msg != "" {
			events.Event(s, v1.EventTypeWarning, "PublishFailed", msg)
		} else if result.IP != "" {
			want = []v1.LoadBalancerIngress{{IP: result.IP}}
		}
		if !reflect.DeepEqual(s.Status.LoadBalancer.Ingress, want) {
			copy := s.DeepCopy()
			copy.Status.LoadBalancer.Ingress = want
			_, err := k.CoreV1().Services(s.Namespace).UpdateStatus(ctx, copy, metav1.UpdateOptions{})
			errs = append(errs, err)
		}
	}
	for id, i := range managed {
		var want []networking.IngressLoadBalancerIngress
		if msg := refused[id]; msg != "" {
			events.Event(i, v1.EventTypeWarning, "IngressFailed", msg)
		} else {
			seen := map[string]bool{}
			for _, rule := range i.Spec.Rules {
				if !seen[rule.Host] {
					want = append(want, networking.IngressLoadBalancerIngress{Hostname: rule.Host})
					seen[rule.Host] = true
				}
			}
		}
		if !reflect.DeepEqual(i.Status.LoadBalancer.Ingress, want) {
			copy := i.DeepCopy()
			copy.Status.LoadBalancer.Ingress = want
			_, err := k.NetworkingV1().Ingresses(i.Namespace).UpdateStatus(ctx, copy, metav1.UpdateOptions{})
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}
