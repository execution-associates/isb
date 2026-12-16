package main

import (
	"context"
	"log"
	"net"
	"net/netip"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	v1 "k8s.io/api/core/v1"
	discovery "k8s.io/api/discovery/v1"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/cache"
	"k8s.io/client-go/tools/record"
)

const clusterSuffix = "svc.cluster.local"

type serviceSnapshot struct {
	vips    []serviceVIP
	records map[string][]string
	links   map[string]map[string]string
	api     map[string]string
}

type services struct {
	current atomic.Pointer[serviceSnapshot]
}

// Start before VK starts admitting pods. Coalesce changes while publishing,
// and retry a failed full snapshot even if the watches subsequently go quiet.
func (s *services) start(ctx context.Context, k kubernetes.Interface, c client, events record.EventRecorder) error {
	if err := ensureIngressClass(ctx, k); err != nil {
		return err
	}
	f := informers.NewSharedInformerFactory(k, 0)
	svcs := f.Core().V1().Services().Informer()
	ing := f.Networking().V1().Ingresses().Informer()
	endpoints := f.Discovery().V1().EndpointSlices().Informer()
	changed := make(chan struct{}, 1)
	enqueue := func(any) {
		select {
		case changed <- struct{}{}:
		default:
		}
	}
	for _, inf := range []cache.SharedIndexInformer{svcs, endpoints, ing} {
		if _, err := inf.AddEventHandler(cache.ResourceEventHandlerFuncs{AddFunc: enqueue, UpdateFunc: func(_, obj any) { enqueue(obj) }, DeleteFunc: enqueue}); err != nil {
			return err
		}
	}
	f.Start(ctx.Done())
	if !cache.WaitForCacheSync(ctx.Done(), svcs.HasSynced, endpoints.HasSynced, ing.HasSynced) {
		return ctx.Err()
	}
	refresh := func() error {
		objects := svcs.GetStore().List()
		view := snapshot(objects, endpoints.GetStore().List())
		if err := c.call(ctx, "service_vip_set", map[string]any{"services": view.vips}, nil); err != nil {
			return err
		}
		if err := c.call(ctx, "pod_dns_set", map[string]any{"records": view.records}, nil); err != nil {
			return err
		}
		s.current.Store(view)
		return publishExposure(ctx, k, c, events, objects, ing.GetStore().List())
	}
	if err := refresh(); err != nil && s.current.Load() == nil {
		return err
	}
	go func() {
		// Retry an initial exposure or status failure without blocking pod startup.
		enqueue(nil)
		// Reinstall routes after replacement of the stack worker.
		replay := time.NewTicker(30 * time.Second)
		defer replay.Stop()
		var retry <-chan time.Time
		for {
			select {
			case <-ctx.Done():
				return
			case <-changed:
			case <-replay.C:
			case <-retry:
			}
			retry = nil
			if err := refresh(); err != nil {
				log.Printf("publishing Services: %v", err)
				retry = time.After(5 * time.Second)
			}
		}
	}()
	return nil
}

func snapshot(services, slicesIn []any) *serviceSnapshot {
	v := &serviceSnapshot{vips: []serviceVIP{}, records: map[string][]string{}, links: map[string]map[string]string{}, api: map[string]string{}}
	byService := map[string][]*discovery.EndpointSlice{}
	for _, obj := range slicesIn {
		es := obj.(*discovery.EndpointSlice)
		if es.AddressType != discovery.AddressTypeIPv4 && es.AddressType != discovery.AddressTypeIPv6 {
			continue
		}
		key := es.Namespace + "/" + es.Labels[discovery.LabelServiceName]
		byService[key] = append(byService[key], es)
	}
	for _, obj := range services {
		svc := obj.(*v1.Service)
		key := svc.Namespace + "/" + svc.Name
		fqdn := svc.Name + "." + svc.Namespace + "." + clusterSuffix
		if svc.Spec.Type == v1.ServiceTypeExternalName {
			continue
		}
		if svc.Spec.ClusterIP == v1.ClusterIPNone {
			for _, es := range byService[key] {
				for _, ep := range es.Endpoints {
					if !svc.Spec.PublishNotReadyAddresses && ep.Conditions.Ready != nil && !*ep.Conditions.Ready {
						continue
					}
					v.records[fqdn] = append(v.records[fqdn], ep.Addresses...)
					if ep.Hostname != nil && *ep.Hostname != "" {
						name := *ep.Hostname + "." + fqdn
						v.records[name] = append(v.records[name], ep.Addresses...)
					}
				}
			}
			continue
		}
		ip, err := netip.ParseAddr(svc.Spec.ClusterIP)
		if err != nil || !ip.Is4() {
			continue
		}
		v.records[fqdn] = []string{svc.Spec.ClusterIP}
		v.vips = append(v.vips, serviceRoutes(svc, ip, byService[key]))
		if v.links[svc.Namespace] == nil {
			v.links[svc.Namespace] = map[string]string{}
		}
		env := v.links[svc.Namespace]
		if key == "default/kubernetes" {
			env = v.api
		}
		addLinks(env, svc, svc.Spec.ClusterIP)
	}
	for name, addrs := range v.records {
		slices.Sort(addrs)
		v.records[name] = slices.Compact(addrs)
	}
	return v
}

func envName(s string) string { return strings.ToUpper(strings.ReplaceAll(s, "-", "_")) }

func addLinks(env map[string]string, svc *v1.Service, host string) {
	prefix := envName(svc.Name)
	for i, p := range svc.Spec.Ports {
		proto := string(p.Protocol)
		if proto == "" {
			proto = "TCP"
		}
		port := strconv.Itoa(int(p.Port))
		scheme := strings.ToLower(proto)
		url := scheme + "://" + net.JoinHostPort(host, port)
		if i == 0 {
			env[prefix+"_SERVICE_HOST"] = host
			env[prefix+"_SERVICE_PORT"] = port
			env[prefix+"_PORT"] = url
		}
		if p.Name != "" {
			env[prefix+"_SERVICE_PORT_"+envName(p.Name)] = port
		}
		link := prefix + "_PORT_" + strconv.Itoa(int(p.Port)) + "_" + proto
		env[link] = url
		env[link+"_PROTO"] = scheme
		env[link+"_ADDR"] = host
		env[link+"_PORT"] = port
	}
}

func (s *services) env(pod *v1.Pod) map[string]string {
	env := map[string]string{}
	if v := s.current.Load(); v != nil {
		links := pod.Spec.EnableServiceLinks == nil || *pod.Spec.EnableServiceLinks
		if links {
			for k, x := range v.links[pod.Namespace] {
				env[k] = x
			}
		}
		for k, x := range v.api {
			if links || k == "KUBERNETES_SERVICE_HOST" || k == "KUBERNETES_SERVICE_PORT" {
				env[k] = x
			}
		}
	}
	return env
}
