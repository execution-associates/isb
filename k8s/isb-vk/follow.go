package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
)

// The ordinary tool client's two-minute deadline must not cut off a follower.
func (c client) followLogs(ctx context.Context, args map[string]any, limit int) (io.ReadCloser, error) {
	data, err := json.Marshal(args)
	if err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.tools+"pod_logs", bytes.NewReader(data))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+c.token)
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "text/event-stream")
	hc := &http.Client{CheckRedirect: httpClient.CheckRedirect, Transport: httpClient.Transport}
	resp, err := hc.Do(req)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode != http.StatusOK || !strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
		defer resp.Body.Close()
		msg, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
		return nil, fmt.Errorf("pod_logs (%s): %s", resp.Status, msg)
	}
	reader, writer := io.Pipe()
	go func() { defer resp.Body.Close(); writer.CloseWithError(copyEvents(writer, resp.Body, limit)) }()
	return &logStream{reader, resp.Body}, nil
}

type logStream struct {
	*io.PipeReader
	body io.Closer
}

func (s *logStream) Close() error { s.PipeReader.Close(); return s.body.Close() }

func copyEvents(out io.Writer, in io.Reader, limit int) error {
	scan := bufio.NewScanner(in)
	scan.Buffer(nil, 32<<20)
	for scan.Scan() {
		data, ok := strings.CutPrefix(scan.Text(), "data:")
		if !ok {
			continue
		}
		var event struct {
			Lines []string
			Done  bool
			Error string
		}
		if err := json.Unmarshal([]byte(data), &event); err != nil {
			return err
		}
		if event.Error != "" {
			return errors.New(event.Error)
		}
		for _, line := range event.Lines {
			line += "\n"
			if limit > 0 && len(line) >= limit {
				_, err := io.WriteString(out, line[:limit])
				return err
			}
			if _, err := io.WriteString(out, line); err != nil {
				return err
			}
			if limit > 0 {
				limit -= len(line)
			}
		}
		if event.Done {
			return nil
		}
	}
	if err := scan.Err(); err != nil {
		return err
	}
	return io.ErrUnexpectedEOF
}

// VK represents both an omitted tailLines and an explicit zero with int(0).
// Preserve the distinction before VK parses the kubelet request.
type zeroTailKey struct{}

func keepZeroTail(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/containerLogs/") && r.URL.Query().Get("tailLines") == "0" {
			r = r.WithContext(context.WithValue(r.Context(), zeroTailKey{}, true))
		}
		next.ServeHTTP(w, r)
	})
}
