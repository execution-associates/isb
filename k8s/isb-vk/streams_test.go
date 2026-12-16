package main

import (
	"context"
	"encoding/json"
	"fmt"
	"github.com/gorilla/websocket"
	"github.com/virtual-kubelet/virtual-kubelet/node/api"
	"io"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/util/exec"
	"net"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
	"time"
)

func streamProvider(t *testing.T, handle http.HandlerFunc) *provider {
	s := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer test" {
			t.Error("missing bearer")
		}
		if r.URL.Path == "/orgs/demo/api/v1/tools/pod_status" {
			fmt.Fprint(w, `{"result":{"pods":[{"name":"web","namespace":"team","uid":"abc","instance":"pod-team-web","phase":"Running","ip":"127.0.0.1"}]}}`)
			return
		}
		handle(w, r)
	}))
	t.Cleanup(s.Close)
	p := &provider{client: client{s.URL + "/orgs/demo/api/v1/tools/", "test"}}
	p.applied.Store(types.NamespacedName{Namespace: "team", Name: "web"}, examplePod())
	return p
}

type interactive struct {
	streams
	tty   bool
	sizes chan api.TermSize
}

func (i *interactive) TTY() bool                   { return i.tty }
func (i *interactive) Stdin() io.Reader            { return strings.NewReader("hello") }
func (i *interactive) Resize() <-chan api.TermSize { return i.sizes }
func TestTerminal(t *testing.T) {
	for _, mode := range []string{"tty", "pipes", "attach"} {
		t.Run(mode, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
			defer cancel()
			cmd := []string{"echo", "a b&+", ""}
			p := streamProvider(t, func(w http.ResponseWriter, r *http.Request) {
				q := r.URL.Query()
				if r.URL.Path != "/orgs/demo/api/v1/terminal" || q.Get("instance") != "pod-team-web" {
					t.Error(r.URL)
				}
				if mode == "attach" {
					if q.Get("attach") != "1" || q.Has("argv") {
						t.Error(q)
					}
				} else if !reflect.DeepEqual(q["argv"], cmd) || q.Has("pipes") != (mode == "pipes") {
					t.Error(q)
				}
				ws, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
				if err != nil {
					t.Error(err)
					return
				}
				defer ws.Close()
				ws.SetReadDeadline(time.Now().Add(4 * time.Second))
				var input, control string
				for range 2 {
					kind, b, err := ws.ReadMessage()
					if err != nil {
						t.Error(err)
						return
					}
					if kind == websocket.BinaryMessage {
						input = string(b)
					} else {
						control = string(b)
					}
				}
				want := `{"cols":90,"rows":42,"type":"resize"}`
				if mode == "pipes" {
					want = `{"type":"eof"}`
					ws.WriteMessage(websocket.BinaryMessage, []byte("\x02err"))
					ws.WriteMessage(websocket.BinaryMessage, []byte("\x01out"))
				} else {
					ws.WriteMessage(websocket.BinaryMessage, []byte("out"))
				}
				if input != "hello" || control != want {
					t.Error(input, control)
				}
				ws.WriteJSON(map[string]any{"type": "exit", "code": 3})
			})
			a := &interactive{tty: mode != "pipes", sizes: make(chan api.TermSize, 1)}
			a.sizes <- api.TermSize{Width: 90, Height: 42}
			close(a.sizes)
			var err error
			if mode == "attach" {
				err = p.AttachToContainer(ctx, "team", "web", "app", a)
			} else {
				err = p.RunInContainer(ctx, "team", "web", "app", cmd, a)
			}
			if exit, ok := err.(exec.ExitError); !ok || exit.ExitStatus() != 3 || a.out.String() != "out" || (mode == "pipes" && a.err.String() != "err") {
				t.Fatal(err, a.out.String(), a.err.String())
			}
		})
	}
}
func TestFollow(t *testing.T) {
	p := streamProvider(t, func(w http.ResponseWriter, r *http.Request) {
		var args map[string]any
		json.NewDecoder(r.Body).Decode(&args)
		if !reflect.DeepEqual(args, map[string]any{"name": "pod-team-web", "follow": true, "previous": true, "timestamps": true, "tail": float64(4), "since": "2025-01-01T00:00:00Z"}) {
			t.Error(args)
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: {\"lines\":[\"one\"]}\n\n")
		w.(http.Flusher).Flush()
		fmt.Fprint(w, "data: {\"lines\":[\"two\"],\"done\":true}\n\n")
	})
	logs, err := p.GetContainerLogs(t.Context(), "team", "web", "app", api.ContainerLogOpts{Follow: true, Previous: true, Timestamps: true, Tail: 4, SinceTime: time.Date(2025, 1, 1, 0, 0, 0, 0, time.UTC), LimitBytes: 6})
	if err != nil {
		t.Fatal(err)
	}
	defer logs.Close()
	b, err := io.ReadAll(logs)
	if err != nil || string(b) != "one\ntw" {
		t.Fatal(string(b), err)
	}
}
func TestPortForward(t *testing.T) {
	p := streamProvider(t, nil)
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer l.Close()
	go func() {
		conn, e := l.Accept()
		if e != nil {
			return
		}
		defer conn.Close()
		b := make([]byte, 4)
		io.ReadFull(conn, b)
		conn.Write(b)
	}()
	client, stream := net.Pipe()
	defer client.Close()
	client.SetDeadline(time.Now().Add(5 * time.Second))
	done := make(chan error, 1)
	go func() { done <- p.PortForward(t.Context(), "team", "web", int32(l.Addr().(*net.TCPAddr).Port), stream) }()
	client.Write([]byte("ping"))
	b, err := io.ReadAll(client)
	if err != nil || string(b) != "ping" {
		t.Fatal(string(b), err)
	}
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

func TestZeroTail(t *testing.T) {
	p := streamProvider(t, func(w http.ResponseWriter, r *http.Request) {
		var args map[string]any
		json.NewDecoder(r.Body).Decode(&args)
		if args["tail"] != float64(0) {
			t.Error(args)
		}
		fmt.Fprint(w, `{"result":{"lines":[]}}`)
	})
	handler := keepZeroTail(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		logs, err := p.GetContainerLogs(r.Context(), "team", "web", "app", api.ContainerLogOpts{})
		if err != nil {
			t.Fatal(err)
		}
		logs.Close()
	}))
	handler.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodGet, "/containerLogs/team/web/app?tailLines=0", nil))
}

func TestCloseQuietFollower(t *testing.T) {
	closed := make(chan struct{})
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	p := streamProvider(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		io.Copy(io.Discard, r.Body)
		w.(http.Flusher).Flush()
		<-r.Context().Done()
		close(closed)
	})
	logs, err := p.GetContainerLogs(ctx, "team", "web", "app", api.ContainerLogOpts{Follow: true})
	if err != nil {
		t.Fatal(err)
	}
	logs.Close()
	select {
	case <-closed:
	case <-ctx.Done():
		t.Fatal("closing logs left the upstream stream open")
	}
}
