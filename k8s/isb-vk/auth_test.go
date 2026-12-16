package main

import (
	"crypto/x509"
	"crypto/x509/pkix"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	authentication "k8s.io/api/authentication/v1"
	authorization "k8s.io/api/authorization/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/kubernetes/fake"
	ktesting "k8s.io/client-go/testing"
)

func TestKubeletAuth(t *testing.T) {
	const cn = "system:apiserver"
	for _, tc := range []struct {
		name, path, method, cert, token, resource string
		want                                      int
	}{
		{"anonymous", "/metrics/resource", "GET", "", "", "", 401},
		{"wrong client", "/containerLogs/ns/web/app", "GET", "other", "", "", 401},
		{"apiserver", "/exec/ns/web/app", "POST", cn, "", "", 204},
		{"invalid", "/metrics/resource", "GET", "", "invalid", "", 401},
		{"denied", "/metrics/resource", "GET", "", "denied", "metrics", 403},
		{"review unavailable", "/metrics/resource", "GET", "", "error", "", 503},
		{"access unavailable", "/stats/summary", "GET", "", "sar-error", "stats", 503},
		{"summary", "/stats/summary?only_cpu_and_memory=true", "GET", "", "ok", "stats", 204},
		{"scrape", "/metrics/resource", "GET", "", "ok", "metrics", 204},
		{"logs", "/containerLogs/ns/web/app", "GET", "", "ok", "", 401},
		{"exec", "/exec/ns/web/app", "GET", "", "ok", "", 401},
		{"other method", "/metrics/resource", "POST", "", "ok", "", 401},
	} {
		t.Run(tc.name, func(t *testing.T) {
			client := fake.NewSimpleClientset()
			client.PrependReactor("create", "tokenreviews", func(a ktesting.Action) (bool, runtime.Object, error) {
				review := a.(ktesting.CreateAction).GetObject().(*authentication.TokenReview)
				if review.Spec.Token != tc.token || tc.token == "" {
					t.Fatal("unexpected token review")
				}
				if tc.token == "error" {
					return true, nil, errors.New("down")
				}
				review.Status = authentication.TokenReviewStatus{Authenticated: tc.token != "invalid", User: authentication.UserInfo{Username: "scraper", UID: "uid", Groups: []string{"group"}, Extra: map[string]authentication.ExtraValue{"key": {"value"}}}}
				return true, review, nil
			})
			checked := false
			client.PrependReactor("create", "subjectaccessreviews", func(a ktesting.Action) (bool, runtime.Object, error) {
				checked = true
				sar := a.(ktesting.CreateAction).GetObject().(*authorization.SubjectAccessReview)
				spec := sar.Spec
				want := authorization.ResourceAttributes{Verb: "get", Version: "v1", Resource: "nodes", Subresource: tc.resource, Name: "isb"}
				if spec.User != "scraper" || spec.UID != "uid" || spec.Groups[0] != "group" || spec.Extra["key"][0] != "value" || !reflect.DeepEqual(spec.ResourceAttributes, &want) {
					t.Fatalf("wrong review %+v", spec)
				}
				if tc.token == "sar-error" {
					return true, nil, errors.New("down")
				}
				sar.Status.Allowed = tc.token == "ok"
				return true, sar, nil
			})
			req := httptest.NewRequest(tc.method, "https://isb"+tc.path, nil)
			if tc.cert != "" {
				req.TLS.VerifiedChains = [][]*x509.Certificate{{{Subject: pkix.Name{CommonName: tc.cert}}}}
			}
			if tc.token != "" {
				req.Header.Set("Authorization", "Bearer "+tc.token)
			}
			w := httptest.NewRecorder()
			kubeletAuth(client, cn, http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(204) })).ServeHTTP(w, req)
			if w.Code != tc.want || checked != (tc.resource != "") {
				t.Fatalf("response %d, access review %v", w.Code, checked)
			}
		})
	}
}
