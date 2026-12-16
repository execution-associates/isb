package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"strconv"
	"strings"
	"time"

	dto "github.com/prometheus/client_model/go"
	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	"k8s.io/client-go/util/exec"
	stats "k8s.io/kubelet/pkg/apis/stats/v1alpha1"
)

func (p *provider) instance(ctx context.Context, ns, name, container string) (string, error) {
	pod, err := p.GetPod(ctx, ns, name)
	if err != nil {
		return "", err
	}
	if len(pod.Spec.Containers) != 1 || pod.Spec.Containers[0].Name != container {
		return "", errdefs.NotFoundf("container %q not found", container)
	}
	row, err := p.lookup(ctx, pod)
	return row.Instance, err
}

func (p *provider) GetContainerLogs(ctx context.Context, ns, name, container string, o api.ContainerLogOpts) (io.ReadCloser, error) {
	instance, err := p.instance(ctx, ns, name, container)
	if err != nil {
		return nil, err
	}
	args := map[string]any{"name": instance}
	if o.Tail > 0 || ctx.Value(zeroTailKey{}) == true {
		args["tail"] = o.Tail
	}
	if !o.SinceTime.IsZero() {
		args["since"] = o.SinceTime.UTC().Format(time.RFC3339Nano)
	} else if o.SinceSeconds > 0 {
		args["since"] = fmt.Sprintf("%ds", o.SinceSeconds)
	}
	if o.Timestamps {
		args["timestamps"] = true
	}
	if o.Previous {
		args["previous"] = true
	}
	if o.Follow {
		args["follow"] = true
		return p.followLogs(ctx, args, o.LimitBytes)
	}
	var result struct{ Lines []string }
	if err = p.call(ctx, "pod_logs", args, &result); err != nil {
		return nil, err
	}
	var buf strings.Builder
	for _, line := range result.Lines {
		buf.WriteString(line)
		if !strings.HasSuffix(line, "\n") {
			buf.WriteByte('\n')
		}
	}
	var reader io.Reader = strings.NewReader(buf.String())
	if o.LimitBytes > 0 {
		reader = io.LimitReader(reader, int64(o.LimitBytes))
	}
	return io.NopCloser(reader), nil
}

func (p *provider) RunInContainer(ctx context.Context, ns, name, container string, cmd []string, a api.AttachIO) error {
	if len(cmd) == 0 || cmd[0] == "" {
		return errdefs.InvalidInput("missing command")
	}
	if a.TTY() || a.Stdin() != nil {
		return p.terminal(ctx, ns, name, container, cmd, a)
	}
	instance, err := p.instance(ctx, ns, name, container)
	if err != nil {
		return err
	}
	var out struct {
		Stdout, Stderr string
		Exit           *int `json:"exit_code"`
		Timeout        bool `json:"timed_out"`
		Truncated      bool
	}
	if err = p.call(ctx, "instance_exec", map[string]any{"name": instance, "argv": cmd}, &out); err != nil {
		return err
	}
	if w := a.Stdout(); w != nil {
		if _, err = io.WriteString(w, out.Stdout); err != nil {
			return err
		}
	}
	if w := a.Stderr(); w != nil {
		if _, err = io.WriteString(w, out.Stderr); err != nil {
			return err
		}
	}
	if out.Timeout {
		return context.DeadlineExceeded
	}
	if out.Exit == nil {
		return errors.New("instance_exec omitted exit code")
	}
	if *out.Exit != 0 {
		return exec.CodeExitError{Err: fmt.Errorf("command exited with status %d", *out.Exit), Code: *out.Exit}
	}
	if out.Truncated {
		return errors.New("instance_exec output truncated")
	}
	return nil
}

func (p *provider) AttachToContainer(ctx context.Context, ns, name, container string, a api.AttachIO) error {
	return p.terminal(ctx, ns, name, container, nil, a)
}
func (p *provider) PortForward(ctx context.Context, ns, name string, port int32, stream io.ReadWriteCloser) error {
	if port < 1 || port > 65535 {
		return errdefs.InvalidInput("invalid port")
	}
	pod, err := p.GetPod(ctx, ns, name)
	if err != nil {
		return err
	}
	row, err := p.lookup(ctx, pod)
	if err != nil {
		return err
	}
	if net.ParseIP(row.IP) == nil || row.Phase != "Running" {
		return errdefs.InvalidInput("pod has no running IP")
	}
	conn, err := (&net.Dialer{Timeout: 30 * time.Second}).DialContext(ctx, "tcp", net.JoinHostPort(row.IP, strconv.Itoa(int(port))))
	if err != nil {
		return err
	}
	defer conn.Close()
	defer stream.Close()
	stop := context.AfterFunc(ctx, func() { conn.Close(); stream.Close() })
	defer stop()
	// Keep reading replies when the client half-closes its request.
	sent := make(chan error, 1)
	go func() {
		_, err := io.Copy(conn, stream)
		sent <- err
		if err != nil {
			conn.Close()
		} else {
			conn.(*net.TCPConn).CloseWrite()
		}
	}()
	_, err = io.Copy(stream, conn)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	select {
	case sendErr := <-sent:
		if sendErr != nil {
			return sendErr
		}
	default:
	}
	return err
}
func (*provider) GetStatsSummary(context.Context) (*stats.Summary, error) {
	return nil, errors.ErrUnsupported
}
func (*provider) GetMetricsResource(context.Context) ([]*dto.MetricFamily, error) {
	return nil, errors.ErrUnsupported
}
