// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package server

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"fmt"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/api"
)

// okHandler answers every request with `204 No Content`.
type okHandler struct{}

func (okHandler) Handle(c echo.Context) error {
	return c.NoContent(http.StatusNoContent)
}

// rejectingIdentity returns a middleware that stands in for the authorizer.
// It records that it ran and rejects the caller, so a request that reaches
// the handler proves the middleware wasn't applied to that route.
func rejectingIdentity(ran *bool) echo.MiddlewareFunc {
	return func(next echo.HandlerFunc) echo.HandlerFunc {
		return func(c echo.Context) error {
			*ran = true
			return echo.NewHTTPError(http.StatusForbidden)
		}
	}
}

func TestInitSiteManagerServerRouteGating(t *testing.T) {
	systemRoutes := []api.Route{
		{Path: "/healthz", Method: http.MethodGet, Handler: okHandler{}},
	}
	siteRoutes := []api.Route{
		{Name: "gated", Path: "/v1/site", Method: http.MethodPost, Handler: okHandler{}, RequireIdentity: true},
		{Name: "open", Path: "/v1/sitecreds", Method: http.MethodPost, Handler: okHandler{}},
	}

	tests := []struct {
		name string
		path string
		// wantIdentity is whether the identity middleware gates the route.
		wantIdentity bool
	}{
		{
			name:         "route requiring an identity is gated",
			path:         "/v1/site",
			wantIdentity: true,
		},
		{
			name: "credentials route stays open to OTP callers",
			path: "/v1/sitecreds",
		},
		{
			name: "system route stays open to probes",
			path: "/healthz",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var ran bool
			e := InitSiteManagerServer(metricsNamespace(), systemRoutes, siteRoutes, rejectingIdentity(&ran))

			method := http.MethodPost
			if tt.path == "/healthz" {
				method = http.MethodGet
			}
			rec := httptest.NewRecorder()
			e.ServeHTTP(rec, httptest.NewRequest(method, tt.path, nil))

			assert.Equal(t, tt.wantIdentity, ran, "identity middleware ran")
			if tt.wantIdentity {
				assert.Equal(t, http.StatusForbidden, rec.Code)
				return
			}
			assert.Equal(t, http.StatusNoContent, rec.Code)
		})
	}
}

func TestInitSiteManagerServerWithoutIdentity(t *testing.T) {
	siteRoutes := []api.Route{
		{Name: "gated", Path: "/v1/site", Method: http.MethodPost, Handler: okHandler{}, RequireIdentity: true},
	}

	// Without an authorizer the gated route is served unauthenticated, which
	// is the behavior of a deployment that has no client CA yet.
	e := InitSiteManagerServer(metricsNamespace(), nil, siteRoutes, nil)

	rec := httptest.NewRecorder()
	e.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/v1/site", nil))

	assert.Equal(t, http.StatusNoContent, rec.Code)
}

// TestSiteRoutesRequireIdentity pins which of the production Site routes are
// reachable without a client certificate.
func TestSiteRoutesRequireIdentity(t *testing.T) {
	open := map[string]bool{}
	for _, route := range api.NewSiteRoutes(nil, 0, nil) {
		require.NotContains(t, open, route.Name, "duplicate route name")
		open[route.Name] = !route.RequireIdentity
	}

	assert.Equal(t, map[string]bool{
		api.CreateSiteRouteName:   false,
		api.GetSiteRouteName:      false,
		api.DeleteSiteRouteName:   false,
		api.RollSiteRouteName:     false,
		api.RegisterSiteRouteName: false,
		// A Site bootstrapping itself authenticates with its OTP.
		api.CreateSiteCredsRouteName: true,
	}, open)
}

// writeKeyPair writes a self signed serving certificate for localhost to
// certFile and keyFile. Its common name identifies the generation of the
// pair, which is all these tests need from it.
func writeKeyPair(t *testing.T, certFile, keyFile, commonName string) {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)
	template := &x509.Certificate{
		SerialNumber: big.NewInt(time.Now().UnixNano()),
		Subject:      pkix.Name{CommonName: commonName},
		DNSNames:     []string{"localhost"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
	require.NoError(t, err)
	keyDER, err := x509.MarshalECPrivateKey(key)
	require.NoError(t, err)

	require.NoError(t, os.WriteFile(certFile, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o600))
	require.NoError(t, os.WriteFile(keyFile, pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER}), 0o600))
}

// servingName is the common name of the keypair these tests hand the server.
const servingName = "site-manager"

func TestServeTLS(t *testing.T) {
	tests := map[string]struct {
		// writePair writes the serving keypair before ServeTLS runs. Without
		// it the paths are missing, which must fail before the port is bound.
		writePair bool
		wantErr   bool
	}{
		"serves the keypair and asks for an identity": {writePair: true},
		"an unusable keypair is rejected":             {wantErr: true},
	}

	for name, tt := range tests {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			certFile := filepath.Join(dir, "tls.crt")
			keyFile := filepath.Join(dir, "tls.key")
			if tt.writePair {
				writeKeyPair(t, certFile, keyFile, servingName)
			}

			e := echo.New()
			e.HideBanner = true
			e.HidePort = true

			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			listener, err := ServeTLS(ctx, e, "127.0.0.1:0", certFile, keyFile)
			if tt.wantErr {
				assert.Error(t, err, "the command must fail rather than listen without a certificate")
				return
			}
			require.NoError(t, err)

			// The callback runs only if the server asked, and the empty
			// certificate stands in for a caller that has no identity to
			// present. The handshake must still complete for it.
			var asked bool
			// The certificate is self signed and only proves which keypair
			// the server holds.
			conn, err := tls.Dial("tcp", listener.Addr().String(), &tls.Config{
				InsecureSkipVerify: true, //nolint:gosec
				GetClientCertificate: func(*tls.CertificateRequestInfo) (*tls.Certificate, error) {
					asked = true
					return &tls.Certificate{}, nil
				},
			})
			require.NoError(t, err)
			defer func() {
				assert.NoError(t, conn.Close())
			}()

			assert.True(t, asked, "the listener must request a client certificate")
			certs := conn.ConnectionState().PeerCertificates
			require.NotEmpty(t, certs)
			assert.Equal(t, servingName, certs[0].Subject.CommonName)
		})
	}
}

// servers counts the servers built so far, so each one gets its own metrics
// namespace.
var servers atomic.Uint64

// metricsNamespace returns a namespace no other server has used, because the
// metrics middleware registers its collectors with the default Prometheus
// registry and panics on a duplicate.
func metricsNamespace() string {
	return fmt.Sprintf("site_manager_test_%d", servers.Add(1))
}
