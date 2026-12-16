package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"flag"
	"fmt"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"runtime"
	"strings"
	"syscall"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/node"
	"github.com/virtual-kubelet/virtual-kubelet/node/nodeutil"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

func main() {
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()
	if err := run(ctx); err != nil {
		log.Fatal(err)
	}
}

func run(ctx context.Context) error {
	cpu := flag.String("cpu", "4", "node CPU capacity")
	memory := flag.String("memory", "8Gi", "node memory capacity")
	pods := flag.String("pods", "110", "node pod capacity")
	ip := flag.String("node-ip", os.Getenv("NODE_IP"), "kubelet IP reachable from the API server")
	cert := flag.String("tls-cert", "", "kubelet certificate file")
	key := flag.String("tls-key", "", "kubelet private key file")
	ca := flag.String("client-ca", "", "CA for the API server's kubelet client certificate")
	cn := flag.String("client-cn", "kube-apiserver-kubelet-client", "required API server client common name")
	tokenFile := flag.String("token-file", "", "read isb token from this file instead of ISB_TOKEN")
	wait := flag.Bool("wait-for-cert", false, "wait for a serving certificate and use its IP SAN as the node IP")
	flag.Parse()
	base, org, token := strings.TrimRight(os.Getenv("ISB_URL"), "/"), os.Getenv("ISB_ORG"), os.Getenv("ISB_TOKEN")
	if *tokenFile != "" {
		b, err := os.ReadFile(*tokenFile)
		if err != nil {
			return err
		}
		token = strings.TrimSpace(string(b))
	}
	if base == "" || org == "" || token == "" {
		return fmt.Errorf("ISB_URL, ISB_ORG and ISB_TOKEN are required")
	}
	if *wait {
		addr, err := waitForCert(ctx, *cert)
		if err != nil {
			return err
		}
		*ip = addr
	}
	if net.ParseIP(*ip) == nil || *cn == "" {
		return fmt.Errorf("set -node-ip and a nonempty -client-cn")
	}
	capacity := v1.ResourceList{}
	for k, v := range map[v1.ResourceName]string{v1.ResourceCPU: *cpu, v1.ResourceMemory: *memory, v1.ResourcePods: *pods} {
		q, err := resource.ParseQuantity(v)
		if err != nil || q.Sign() <= 0 {
			return fmt.Errorf("invalid %s capacity %q", k, v)
		}
		capacity[k] = q
	}
	p := &provider{client: client{base + "/orgs/" + url.PathEscape(org) + "/api/v1/tools/", token}}
	mux := http.NewServeMux()
	// NewNode wires the NodeController, lease, filtered PodController and HTTPS listener.
	n, err := nodeutil.NewNode("isb", func(cfg nodeutil.ProviderConfig) (nodeutil.Provider, node.NodeProvider, error) {
		configureNode(cfg.Node, *ip, capacity)
		return p, nil, nil
	}, func(cfg *nodeutil.NodeConfig) error {
		p.volumes.accounts = cfg.Client.CoreV1()
		p.volumes.kube = cfg.Client
		cfg.SkipDownwardAPIResolution = true
		cfg.Handler = keepZeroTail(mux)
		cfg.StreamCreationTimeout = 30 * time.Second
		cfg.StreamIdleTimeout = 4 * time.Minute
		return nil
	}, nodeutil.WithPodControllerConfigOverrides(func(cfg *node.PodControllerConfig) error {
		p.events = cfg.EventRecorder
		if err := p.services.start(ctx, p.volumes.kube, p.client, p.events); err != nil {
			return err
		}
		if err := (provisioner{p.volumes.kube, p.client, p.events}).start(ctx); err != nil {
			return err
		}
		return p.watchVolumes(ctx, cfg)
	}),
		nodeutil.AttachProviderRoutes(mux), nodeutil.WithTLSConfig(nodeutil.WithKeyPairFromPath(*cert, *key), nodeutil.WithCAFromPath(*ca), func(cfg *tls.Config) error {
			cfg.VerifyConnection = func(state tls.ConnectionState) error {
				if len(state.VerifiedChains) == 0 || state.PeerCertificates[0].Subject.CommonName != *cn {
					return fmt.Errorf("expected API server client %q", *cn)
				}
				return nil
			}
			return nil
		}))
	if err != nil {
		return err
	}
	return n.Run(ctx)
}

func configureNode(n *v1.Node, ip string, capacity v1.ResourceList) {
	n.Labels[v1.LabelOSStable] = "linux"
	n.Labels[v1.LabelArchStable] = runtime.GOARCH
	n.Status.NodeInfo = v1.NodeSystemInfo{OperatingSystem: "linux", Architecture: runtime.GOARCH, ContainerRuntimeVersion: "isb://phase0"}
	n.Status.Addresses = []v1.NodeAddress{{Type: v1.NodeInternalIP, Address: ip}}
	n.Status.DaemonEndpoints.KubeletEndpoint.Port = 10250
	n.Status.Capacity = capacity
	n.Status.Allocatable = capacity.DeepCopy()
	// Ready must be True or the scheduler taints the node not-ready and places
	// nothing on it; the pressure conditions are False.
	now := metav1.Now()
	n.Status.Conditions = []v1.NodeCondition{{Type: v1.NodeReady, Status: v1.ConditionTrue, Reason: "KubeletReady", LastHeartbeatTime: now, LastTransitionTime: now}}
	for _, t := range []v1.NodeConditionType{v1.NodeMemoryPressure, v1.NodeDiskPressure, v1.NodePIDPressure, v1.NodeNetworkUnavailable} {
		n.Status.Conditions = append(n.Status.Conditions, v1.NodeCondition{Type: t, Status: v1.ConditionFalse, LastHeartbeatTime: now, LastTransitionTime: now})
	}
}

// The signer only knows the address after the instance starts. A copy can
// expose a partial file, so wait for the complete PEM block before parsing.
func waitForCert(ctx context.Context, path string) (string, error) {
	if path == "" {
		return "", fmt.Errorf("-wait-for-cert requires -tls-cert")
	}
	tick := time.NewTicker(time.Second)
	defer tick.Stop()
	for {
		data, err := os.ReadFile(path)
		if err != nil && !os.IsNotExist(err) {
			return "", err
		}
		if block, _ := pem.Decode(data); block != nil {
			cert, err := x509.ParseCertificate(block.Bytes)
			if err != nil {
				return "", err
			}
			if len(cert.IPAddresses) != 1 {
				return "", fmt.Errorf("expected one node IP in %s", path)
			}
			return cert.IPAddresses[0].String(), nil
		}
		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-tick.C:
		}
	}
}
