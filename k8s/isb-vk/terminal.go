package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"sync"

	"github.com/gorilla/websocket"
	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	"k8s.io/client-go/util/exec"
)

func (p *provider) terminal(ctx context.Context, ns, name, container string, cmd []string, a api.AttachIO) error {
	instance, vm, err := p.instance(ctx, ns, name, container)
	if err != nil {
		return err
	}
	if vm {
		cmd = vmCommand(container, cmd, a.TTY(), a.Stdin() != nil)
	}
	q := url.Values{"instance": {instance}}
	pipes := cmd != nil && !a.TTY()
	if cmd == nil {
		q.Set("attach", "1")
	} else {
		q["argv"] = cmd
	}
	if pipes {
		q.Set("pipes", "1")
	}
	endpoint := "ws" + strings.TrimPrefix(strings.TrimSuffix(p.tools, "tools/"), "http") + "terminal?" + q.Encode()
	ws, resp, err := websocket.DefaultDialer.DialContext(ctx, endpoint, http.Header{"Authorization": {"Bearer " + p.token}})
	if err != nil {
		if resp != nil {
			resp.Body.Close()
		}
		return err
	}
	defer ws.Close()
	ws.SetReadLimit(128 << 10)
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	stop := context.AfterFunc(ctx, func() { ws.Close() })
	defer stop()
	// Gorilla allows one writer. Resize must still work during a blocking stdin read.
	var mu sync.Mutex
	send := func(kind int, b []byte) bool {
		mu.Lock()
		defer mu.Unlock()
		if ws.WriteMessage(kind, b) != nil {
			ws.Close()
			return false
		}
		return true
	}
	if input := a.Stdin(); input != nil {
		if closer, ok := input.(io.Closer); ok {
			defer closer.Close()
		}
		go func() {
			buf := make([]byte, 32<<10)
			for ctx.Err() == nil {
				n, e := input.Read(buf)
				if n > 0 && !send(websocket.BinaryMessage, buf[:n]) {
					return
				}
				if e != nil {
					if pipes {
						send(websocket.TextMessage, []byte(`{"type":"eof"}`))
					}
					return
				}
			}
		}()
	}
	if sizes := a.Resize(); a.TTY() && sizes != nil {
		go func() {
			for {
				select {
				case <-ctx.Done():
					return
				case size, ok := <-sizes:
					if !ok {
						return
					}
					b, _ := json.Marshal(map[string]any{"type": "resize", "cols": size.Width, "rows": size.Height})
					if !send(websocket.TextMessage, b) {
						return
					}
				}
			}
		}()
	}
	for {
		kind, b, err := ws.ReadMessage()
		if err != nil {
			if ctx.Err() != nil {
				return ctx.Err()
			}
			return err
		}
		if kind == websocket.BinaryMessage {
			w := a.Stdout()
			if pipes {
				if len(b) == 0 || (b[0] != 1 && b[0] != 2) {
					return errors.New("invalid exec output channel")
				}
				if b[0] == 2 {
					w = a.Stderr()
				}
				b = b[1:]
			}
			if w != nil {
				if _, err = w.Write(b); err != nil {
					return err
				}
			}
			continue
		}
		var msg struct {
			Type, Message string
			Code          *int
		}
		if err = json.Unmarshal(b, &msg); err != nil {
			return err
		}
		switch msg.Type {
		case "error":
			return errors.New(msg.Message)
		case "exit":
			if msg.Code == nil {
				if cmd == nil {
					return nil
				}
				return errors.New("terminal omitted exit status")
			}
			if *msg.Code != 0 {
				return exec.CodeExitError{Err: fmt.Errorf("command exited with status %d", *msg.Code), Code: *msg.Code}
			}
			return nil
		}
	}
}
