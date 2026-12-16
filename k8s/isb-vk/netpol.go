package main

import (
	"context"
	"log"
	"maps"
	"net/netip"
	"slices"
	"time"

	v1 "k8s.io/api/core/v1"
	netv1 "k8s.io/api/networking/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/util/intstr"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/cache"
)

type podACL struct {
	Namespace string       `json:"namespace"`
	Name      string       `json:"name"`
	UID       string       `json:"uid"`
	Ingress   aclDirection `json:"ingress"`
	Egress    aclDirection `json:"egress"`
}
type aclDirection struct {
	Isolated bool      `json:"isolated"`
	Rules    []aclRule `json:"rules,omitempty"`
}
type aclRule struct {
	Peers    []string    `json:"peers"`
	Protocol v1.Protocol `json:"protocol,omitempty"`
	Port     int32       `json:"port,omitempty"`
	EndPort  *int32      `json:"end_port,omitempty"`
}

// Never clear an owner's rules from a partially populated informer cache.
func watchPolicies(ctx context.Context, k kubernetes.Interface, c client) error {
	f := informers.NewSharedInformerFactory(k, 0)
	pods := f.Core().V1().Pods().Informer()
	namespaces := f.Core().V1().Namespaces().Informer()
	policies := f.Networking().V1().NetworkPolicies().Informer()
	changed := make(chan struct{}, 1)
	enqueue := func(any) {
		select {
		case changed <- struct{}{}:
		default:
		}
	}
	// Readiness and probe updates do not change the selected peers.
	update := func(old, next any) {
		if a, ok := old.(*v1.Pod); ok {
			b := next.(*v1.Pod)
			if a.UID == b.UID && a.Spec.NodeName == b.Spec.NodeName && a.Status.PodIP == b.Status.PodIP &&
				a.Status.Phase == b.Status.Phase && maps.Equal(a.Labels, b.Labels) {
				return
			}
		}
		enqueue(next)
	}
	for _, i := range []cache.SharedIndexInformer{pods, namespaces, policies} {
		if _, err := i.AddEventHandler(cache.ResourceEventHandlerFuncs{AddFunc: enqueue, UpdateFunc: update, DeleteFunc: enqueue}); err != nil {
			return err
		}
	}
	f.Start(ctx.Done())
	if !cache.WaitForCacheSync(ctx.Done(), pods.HasSynced, namespaces.HasSynced, policies.HasSynced) {
		return ctx.Err()
	}
	go func() {
		// Also replay for late instance creation and changes to infrastructure IPs.
		tick := time.NewTicker(30 * time.Second)
		defer tick.Stop()
		enqueue(nil)
		var retry <-chan time.Time
		for {
			select {
			case <-ctx.Done():
				return
			case <-tick.C:
			case <-changed:
			case <-retry:
			}
			retry = nil
			snapshot := policySnapshot(pods.GetStore().List(), namespaces.GetStore().List(), policies.GetStore().List())
			if err := c.call(ctx, "pod_acl_set", map[string]any{"pods": snapshot}, nil); err != nil {
				log.Printf("applying NetworkPolicies: %v", err)
				retry = time.After(3 * time.Second)
			}
		}
	}()
	return nil
}

func selects(s *metav1.LabelSelector, set map[string]string) bool {
	sel, err := metav1.LabelSelectorAsSelector(s)
	return err == nil && sel.Matches(labels.Set(set))
}

type policyView struct {
	namespaces map[string]map[string]string
	pods       map[string]*v1.Pod
}

func policySnapshot(objects, namespaces, policies []any) []podACL {
	view := policyView{map[string]map[string]string{}, map[string]*v1.Pod{}}
	for _, o := range namespaces {
		ns := o.(*v1.Namespace)
		view.namespaces[ns.Name] = ns.Labels
	}
	for _, o := range objects {
		p := o.(*v1.Pod)
		ip, err := netip.ParseAddr(p.Status.PodIP)
		if p.Spec.NodeName == "isb" && err == nil && ip.Is4() && !p.Spec.HostNetwork && p.Status.Phase != v1.PodSucceeded && p.Status.Phase != v1.PodFailed {
			view.pods[ip.String()] = p
		}
	}
	out := []podACL{}
	for _, o := range objects {
		p := o.(*v1.Pod)
		if p.Spec.NodeName != "isb" {
			continue
		}
		a := podACL{Namespace: p.Namespace, Name: p.Name, UID: string(p.UID)}
		for _, obj := range policies {
			policy := obj.(*netv1.NetworkPolicy)
			s := policy.Spec
			if policy.Namespace != p.Namespace || !selects(&s.PodSelector, p.Labels) {
				continue
			}
			if len(s.PolicyTypes) == 0 || slices.Contains(s.PolicyTypes, netv1.PolicyTypeIngress) {
				a.Ingress.Isolated = true
				for _, r := range s.Ingress {
					a.Ingress.Rules = append(a.Ingress.Rules, view.rules(p, r.From, r.Ports, true)...)
				}
			}
			if (len(s.PolicyTypes) == 0 && len(s.Egress) > 0) || slices.Contains(s.PolicyTypes, netv1.PolicyTypeEgress) {
				a.Egress.Isolated = true
				for _, r := range s.Egress {
					a.Egress.Rules = append(a.Egress.Rules, view.rules(p, r.To, r.Ports, false)...)
				}
			}
		}
		if a.Ingress.Isolated || a.Egress.Isolated {
			out = append(out, a)
		}
	}
	return out
}

func (v policyView) peers(ns string, peers []netv1.NetworkPolicyPeer) []string {
	if len(peers) == 0 {
		return []string{"0.0.0.0/0"}
	}
	var addresses []string
	for _, peer := range peers {
		if peer.IPBlock != nil {
			addresses = append(addresses, blockPeers(peer.IPBlock)...)
			continue
		}
		for ip, p := range v.pods {
			if peer.NamespaceSelector == nil {
				if p.Namespace != ns {
					continue
				}
			} else if l, ok := v.namespaces[p.Namespace]; !ok || !selects(peer.NamespaceSelector, l) {
				continue
			}
			if peer.PodSelector == nil || selects(peer.PodSelector, p.Labels) {
				addresses = append(addresses, ip)
			}
		}
	}
	slices.Sort(addresses)
	return slices.Compact(addresses)
}

// A named port belongs to the destination. Resolve it separately on each
// egress peer so the port of one pod never grants access to another.
func (v policyView) rules(p *v1.Pod, peers []netv1.NetworkPolicyPeer, ports []netv1.NetworkPolicyPort, ingress bool) []aclRule {
	ips := v.peers(p.Namespace, peers)
	if len(ips) == 0 {
		return nil
	}
	if len(ports) == 0 {
		return []aclRule{{Peers: ips}}
	}
	var result []aclRule
	for _, port := range ports {
		proto := v1.ProtocolTCP
		if port.Protocol != nil {
			proto = *port.Protocol
		}
		if proto != v1.ProtocolTCP && proto != v1.ProtocolUDP {
			continue
		}
		r := aclRule{Peers: ips, Protocol: proto, EndPort: port.EndPort}
		if port.Port == nil || port.Port.Type == intstr.Int {
			if port.Port != nil {
				r.Port = port.Port.IntVal
			}
			result = append(result, r)
			continue
		}
		add := func(dest *v1.Pod, addresses []string) {
			for _, container := range dest.Spec.Containers {
				for _, cp := range container.Ports {
					if cp.Name == port.Port.StrVal && (cp.Protocol == proto || cp.Protocol == "" && proto == v1.ProtocolTCP) {
						result = append(result, aclRule{Peers: addresses, Protocol: proto, Port: cp.ContainerPort})
						return
					}
				}
			}
		}
		if ingress {
			add(p, ips)
			continue
		}
		for ip, dest := range v.pods {
			if containsPeer(ips, ip) {
				add(dest, []string{ip})
			}
		}
	}
	return result
}
func containsPeer(peers []string, ip string) bool {
	for _, peer := range peers {
		if peer == ip {
			return true
		}
		if prefix, err := netip.ParsePrefix(peer); err == nil && prefix.Contains(netip.MustParseAddr(ip)) {
			return true
		}
	}
	return false
}

// Split only the branches intersecting an exception. An explicit reject
// would override a second policy granting access to the excluded addresses.
func blockPeers(b *netv1.IPBlock) []string {
	root, err := netip.ParsePrefix(b.CIDR)
	if err != nil || !root.Addr().Is4() {
		return nil
	}
	var except []netip.Prefix
	for _, raw := range b.Except {
		x, err := netip.ParsePrefix(raw)
		if err != nil {
			return nil
		}
		except = append(except, x.Masked())
	}
	var result []string
	var visit func(netip.Prefix)
	visit = func(p netip.Prefix) {
		for _, x := range except {
			if x.Contains(p.Addr()) && x.Bits() <= p.Bits() {
				return
			}
			if !p.Overlaps(x) {
				continue
			}
			n := p.Bits()
			a := p.Addr().As4()
			a[n/8] |= 1 << (7 - n%8)
			visit(netip.PrefixFrom(p.Addr(), n+1))
			visit(netip.PrefixFrom(netip.AddrFrom4(a), n+1))
			return
		}
		result = append(result, p.String())
	}
	visit(root.Masked())
	return result
}
