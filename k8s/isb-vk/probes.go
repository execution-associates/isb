package main

import (
	"fmt"
	"strconv"
	"strings"

	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/util/intstr"
)

type probes struct {
	Startup   *probe `json:"startup,omitempty"`
	Readiness *probe `json:"readiness,omitempty"`
	Liveness  *probe `json:"liveness,omitempty"`
}

type probe struct {
	Exec      []string `json:"exec,omitempty"`
	HTTP      *httpGet `json:"http_get,omitempty"`
	TCP       int32    `json:"tcp_socket,omitempty"`
	Delay     int32    `json:"initial_delay_seconds,omitempty"`
	Period    int32    `json:"period_seconds,omitempty"`
	Timeout   int32    `json:"timeout_seconds,omitempty"`
	Failures  int32    `json:"failure_threshold,omitempty"`
	Successes int32    `json:"success_threshold,omitempty"`
	Grace     int64    `json:"termination_grace_period_seconds,omitempty"`
}

type httpGet struct {
	Port    int32        `json:"port"`
	Path    string       `json:"path,omitempty"`
	Scheme  v1.URIScheme `json:"scheme,omitempty"`
	Headers [][2]string  `json:"headers,omitempty"`
}

func (s *spec) configure(c v1.Container, pod *v1.PodSpec) error {
	if pod.Resources != nil {
		return fmt.Errorf("isb does not support pod-level resources, set resources on the container")
	}
	if len(c.Resources.Claims) > 0 || len(pod.ResourceClaims) > 0 {
		return fmt.Errorf("isb does not support resource claims")
	}
	// Requests supply defaults per resource. Incus allocates whole CPUs.
	for _, list := range []v1.ResourceList{c.Resources.Requests, c.Resources.Limits} {
		for name, q := range list {
			if q.Sign() < 0 || (q.Sign() > 0 && q.Value() <= 0) {
				return fmt.Errorf("invalid %s quantity %s", name, q.String())
			}
			value := strconv.FormatInt(q.Value(), 10)
			if q.IsZero() {
				value = ""
			}
			switch name {
			case v1.ResourceCPU:
				s.CPUs = value
			case v1.ResourceMemory:
				s.Memory = value
			default:
				return fmt.Errorf("isb does not support resource %q", name)
			}
		}
	}
	for _, item := range []struct {
		name string
		src  *v1.Probe
		dst  **probe
	}{
		{"startup", c.StartupProbe, &s.Startup},
		{"readiness", c.ReadinessProbe, &s.Readiness},
		{"liveness", c.LivenessProbe, &s.Liveness},
	} {
		if item.src == nil {
			continue
		}
		p, err := translateProbe(item.src, c.Ports, item.name == "readiness")
		if err != nil {
			return fmt.Errorf("%sProbe: %w", item.name, err)
		}
		*item.dst = p
	}
	return nil
}

func translateProbe(p *v1.Probe, ports []v1.ContainerPort, readiness bool) (*probe, error) {
	out := &probe{Delay: p.InitialDelaySeconds, Period: p.PeriodSeconds, Timeout: p.TimeoutSeconds, Failures: p.FailureThreshold, Successes: p.SuccessThreshold}
	if out.Delay < 0 || out.Period < 0 || out.Timeout < 0 || out.Failures < 0 || out.Successes < 0 || (!readiness && out.Successes > 1) {
		return nil, fmt.Errorf("invalid probe timing or threshold")
	}
	if p.TerminationGracePeriodSeconds != nil {
		out.Grace = *p.TerminationGracePeriodSeconds
		if readiness || out.Grace < 1 || out.Grace > 1<<32-1 {
			return nil, fmt.Errorf("invalid probe terminationGracePeriodSeconds")
		}
	}
	if p.GRPC != nil {
		return nil, fmt.Errorf("isb does not support gRPC probes")
	}
	if p.Exec != nil {
		if p.HTTPGet != nil || p.TCPSocket != nil || len(p.Exec.Command) == 0 || p.Exec.Command[0] == "" {
			return nil, fmt.Errorf("expected exec command only")
		}
		out.Exec = p.Exec.Command
		return out, nil
	}
	if (p.HTTPGet == nil) == (p.TCPSocket == nil) {
		return nil, fmt.Errorf("expected one of exec, httpGet or tcpSocket")
	}
	var host string
	var port intstr.IntOrString
	if h := p.HTTPGet; h != nil {
		host, port = h.Host, h.Port
	} else {
		host, port = p.TCPSocket.Host, p.TCPSocket.Port
	}
	if host != "" {
		return nil, fmt.Errorf("isb probes can only target the pod IP, omit host")
	}
	number := port.IntVal
	if port.Type == intstr.String {
		number = 0
		for _, cp := range ports {
			if cp.Name == port.StrVal && cp.Name != "" && (cp.Protocol == "" || cp.Protocol == v1.ProtocolTCP) {
				number = cp.ContainerPort
				break
			}
		}
	}
	if number < 1 || number > 65535 {
		return nil, fmt.Errorf("invalid or unknown TCP port %q", port.String())
	}
	if h := p.HTTPGet; h != nil {
		if h.Scheme != "" && h.Scheme != v1.URISchemeHTTP && h.Scheme != v1.URISchemeHTTPS {
			return nil, fmt.Errorf("unsupported HTTP scheme %q", h.Scheme)
		}
		if h.Path != "" && (!strings.HasPrefix(h.Path, "/") || strings.ContainsAny(h.Path, " \r\n\t")) {
			return nil, fmt.Errorf("invalid HTTP probe path")
		}
		out.HTTP = &httpGet{Port: number, Path: h.Path, Scheme: h.Scheme}
		for _, header := range h.HTTPHeaders {
			switch strings.ToLower(header.Name) {
			case "host", "connection", "content-length", "transfer-encoding":
				return nil, fmt.Errorf("unsupported probe header %q", header.Name)
			}
			out.HTTP.Headers = append(out.HTTP.Headers, [2]string{header.Name, header.Value})
		}
	} else {
		out.TCP = number
	}
	return out, nil
}
