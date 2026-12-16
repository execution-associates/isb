package main

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"testing"
)

func TestWaitForCert(t *testing.T) {
	path := filepath.Join(t.TempDir(), "node.crt")
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	for _, partial := range []string{"", "-----BEGIN CERTIFICATE-----\nAAAA"} {
		if err := os.WriteFile(path, []byte(partial), 0644); err != nil {
			t.Fatal(err)
		}
		if _, err := waitForCert(ctx, path); !errors.Is(err, context.Canceled) {
			t.Fatalf("waiting for incomplete copy: %v", err)
		}
	}
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	cert := &x509.Certificate{SerialNumber: big.NewInt(1), IPAddresses: []net.IP{net.ParseIP("192.0.2.1")}}
	der, err := x509.CreateCertificate(rand.Reader, cert, cert, pub, priv)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0644); err != nil {
		t.Fatal(err)
	}
	ip, err := waitForCert(ctx, path)
	if err != nil || ip != "192.0.2.1" {
		t.Fatalf("node IP %q, %v", ip, err)
	}
}
