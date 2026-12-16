package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"time"

	"github.com/virtual-kubelet/virtual-kubelet/errdefs"
	v1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/types"
)

type client struct{ tools, token string }

var httpClient = &http.Client{Timeout: 2 * time.Minute, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}

func (c client) call(ctx context.Context, tool string, args, out any) error {
	return c.callWithClient(ctx, httpClient, tool, args, out)
}

func (c client) callWithClient(ctx context.Context, hc *http.Client, tool string, args, out any) error {
	body, err := json.Marshal(args)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.tools+tool, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+c.token)
	req.Header.Set("Content-Type", "application/json")
	resp, err := hc.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	var envelope struct {
		Result         json.RawMessage
		Error, Message string
	}
	if err = json.NewDecoder(resp.Body).Decode(&envelope); err != nil {
		return fmt.Errorf("%s (%s): %w", tool, resp.Status, err)
	}
	if resp.StatusCode != http.StatusOK || envelope.Error != "" {
		err = fmt.Errorf("%s (%s) %s: %s", tool, resp.Status, envelope.Error, envelope.Message)
		switch envelope.Error {
		case "not_found":
			return errdefs.AsNotFound(err)
		case "invalid", "bad_request":
			return errdefs.AsInvalidInput(err)
		}
		return err
	}
	if out == nil {
		return nil
	}
	return json.Unmarshal(envelope.Result, out)
}

type status struct {
	Containers                             []status
	State                                  v1.PodPhase
	Initializing                           bool     `json:"initializing"`
	Init                                   []status `json:"init_statuses"`
	Name, Namespace, Instance, IP, Message string
	UID                                    types.UID
	Phase                                  v1.PodPhase
	Ready                                  bool
	Restarts                               int32
	StartedAt                              int64  `json:"started_at"`
	ExitCode                               *int32 `json:"exit_code"`
}

func (c client) list(ctx context.Context, ns, name string) ([]status, error) {
	filter := map[string]string{}
	if name != "" {
		filter["name"] = name
		filter["namespace"] = ns
	}
	var result struct{ Pods []status }
	err := c.call(ctx, "pod_status", filter, &result)
	return result.Pods, err
}

func (c client) lookup(ctx context.Context, pod *v1.Pod) (status, error) {
	rows, err := c.list(ctx, pod.Namespace, pod.Name)
	if err != nil {
		return status{}, err
	}
	for _, row := range rows {
		if row.Namespace == pod.Namespace && row.Name == pod.Name && row.UID == pod.UID && row.Instance != "" {
			return row, nil
		}
	}
	return status{}, errdefs.NotFoundf("pod %s/%s (%s) not found", pod.Namespace, pod.Name, pod.UID)
}
