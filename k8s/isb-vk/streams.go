package main

import (
	"context"
	"errors"
	"fmt"
	"io"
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
	if o.Follow || o.Previous || o.Timestamps {
		return nil, errdefs.InvalidInput("isb does not support follow, previous or timestamps")
	}
	instance, err := p.instance(ctx, ns, name, container)
	if err != nil {
		return nil, err
	}
	args := map[string]any{"name": instance}
	if o.Tail > 0 {
		args["tail"] = o.Tail
	}
	if !o.SinceTime.IsZero() {
		o.SinceSeconds = max(1, int(time.Since(o.SinceTime).Seconds())+1)
	}
	if o.SinceSeconds > 0 {
		args["since"] = fmt.Sprintf("%ds", o.SinceSeconds)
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
	if a.TTY() || a.Stdin() != nil {
		return errdefs.InvalidInput("isb exec does not support TTY or stdin")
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

func (*provider) AttachToContainer(context.Context, string, string, string, api.AttachIO) error {
	return errors.ErrUnsupported
}
func (*provider) PortForward(context.Context, string, string, int32, io.ReadWriteCloser) error {
	return errors.ErrUnsupported
}
func (*provider) GetStatsSummary(context.Context) (*stats.Summary, error) {
	return nil, errors.ErrUnsupported
}
func (*provider) GetMetricsResource(context.Context) ([]*dto.MetricFamily, error) {
	return nil, errors.ErrUnsupported
}
