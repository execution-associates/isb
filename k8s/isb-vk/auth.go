package main

import (
	"context"
	"net/http"
	"strings"
	"time"

	authentication "k8s.io/api/authentication/v1"
	authorization "k8s.io/api/authorization/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
)

// Bearer authentication is deliberately limited to two read-only routes.
// All streaming and pod routes still require the API server's verified cert.
func kubeletAuth(client kubernetes.Interface, cn string, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.TLS != nil && len(r.TLS.VerifiedChains) > 0 && r.TLS.VerifiedChains[0][0].Subject.CommonName == cn {
			next.ServeHTTP(w, r)
			return
		}
		resource := ""
		switch r.URL.Path {
		case "/stats/summary":
			resource = "stats"
		case "/metrics/resource":
			resource = "metrics"
		}
		scheme, token, _ := strings.Cut(r.Header.Get("Authorization"), " ")
		if r.TLS == nil || r.Method != http.MethodGet || resource == "" || !strings.EqualFold(scheme, "Bearer") || token == "" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
		defer cancel()
		review, err := client.AuthenticationV1().TokenReviews().Create(ctx, &authentication.TokenReview{Spec: authentication.TokenReviewSpec{Token: token}}, metav1.CreateOptions{})
		if err != nil {
			http.Error(w, "authentication unavailable", http.StatusServiceUnavailable)
			return
		}
		user := review.Status.User
		if !review.Status.Authenticated || review.Status.Error != "" || user.Username == "" || user.Username == "system:anonymous" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		extra := make(map[string]authorization.ExtraValue, len(user.Extra))
		for k, v := range user.Extra {
			extra[k] = authorization.ExtraValue(v)
		}
		access, err := client.AuthorizationV1().SubjectAccessReviews().Create(ctx, &authorization.SubjectAccessReview{Spec: authorization.SubjectAccessReviewSpec{
			User: user.Username, UID: user.UID, Groups: user.Groups, Extra: extra,
			ResourceAttributes: &authorization.ResourceAttributes{Verb: "get", Version: "v1", Resource: "nodes", Subresource: resource, Name: "isb"},
		}}, metav1.CreateOptions{})
		if err != nil {
			http.Error(w, "authorization unavailable", http.StatusServiceUnavailable)
			return
		}
		if !access.Status.Allowed || access.Status.Denied || access.Status.EvaluationError != "" {
			http.Error(w, "forbidden", http.StatusForbidden)
			return
		}
		next.ServeHTTP(w, r)
	})
}
