package main

import (
	v1 "k8s.io/api/core/v1"
	discovery "k8s.io/api/discovery/v1"
	"net/netip"
)

type serviceVIP struct {
	Namespace string    `json:"namespace"`
	Name      string    `json:"name"`
	IP        string    `json:"ip"`
	Ports     []vipPort `json:"ports"`
}
type vipPort struct {
	Port     int32        `json:"port"`
	Backends []vipBackend `json:"backends"`
}
type vipBackend struct {
	IP   string `json:"ip"`
	Port int32  `json:"port"`
}

// EndpointSlices resolve named targetPorts separately for each set of pods.
// The same Service port can point to different ports during a rollout.
func serviceRoutes(svc *v1.Service, ip netip.Addr, slices []*discovery.EndpointSlice) serviceVIP {
	vip := serviceVIP{svc.Namespace, svc.Name, ip.String(), []vipPort{}}
	subnet := netip.PrefixFrom(ip, 24).Masked()
	for _, p := range svc.Spec.Ports {
		if p.Protocol != "" && p.Protocol != v1.ProtocolTCP {
			continue
		}
		listener := vipPort{p.Port, []vipBackend{}}
		for _, es := range slices {
			if es.AddressType != discovery.AddressTypeIPv4 {
				continue
			}
			target := tcpTarget(es.Ports, p.Name)
			if target == 0 {
				continue
			}
			for _, ep := range es.Endpoints {
				if ep.Conditions.Ready != nil && !*ep.Conditions.Ready {
					continue
				}
				for _, raw := range ep.Addresses {
					// A selectorless Service can point outside the org. Don't
					// let one unsupported address block the entire snapshot.
					addr, err := netip.ParseAddr(raw)
					if err != nil || !subnet.Contains(addr) || addr.As4()[3] < 2 || addr.As4()[3] > 191 {
						continue
					}
					listener.Backends = append(listener.Backends, vipBackend{raw, target})
				}
			}
		}
		vip.Ports = append(vip.Ports, listener)
	}
	return vip
}

func tcpTarget(ports []discovery.EndpointPort, name string) int32 {
	for _, p := range ports {
		if p.Port == nil || (p.Protocol != nil && *p.Protocol != v1.ProtocolTCP) {
			continue
		}
		if (p.Name == nil && name == "") || (p.Name != nil && *p.Name == name) {
			return *p.Port
		}
	}
	return 0
}
