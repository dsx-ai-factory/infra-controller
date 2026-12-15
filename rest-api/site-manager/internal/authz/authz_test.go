// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package authz

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"math/big"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

const (
	apiIdentity      = "spiffe://nico.local/nico-rest/sa/nico-rest-api"
	workflowIdentity = "spiffe://nico.local/nico-rest/sa/nico-rest-workflow"
)

// testCA signs the client certificates of one test.
type testCA struct {
	cert *x509.Certificate
	key  *ecdsa.PrivateKey
	pem  []byte
}

func newTestCA(t *testing.T) testCA {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)
	template := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "Test CA"},
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign,
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(time.Hour),
	}
	der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
	require.NoError(t, err)
	cert, err := x509.ParseCertificate(der)
	require.NoError(t, err)
	return testCA{cert: cert, key: key, pem: pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})}
}

// clientOptions varies the parts of a client certificate the authorizer checks.
type clientOptions struct {
	uris       []string
	expired    bool
	serverOnly bool
}

func (ca testCA) client(t *testing.T, o clientOptions) *x509.Certificate {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)
	template := &x509.Certificate{
		SerialNumber: big.NewInt(2),
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth},
	}
	if o.expired {
		template.NotAfter = time.Now().Add(-time.Minute)
	}
	if o.serverOnly {
		template.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}
	}
	for _, value := range o.uris {
		uri, parseErr := url.Parse(value)
		require.NoError(t, parseErr)
		template.URIs = append(template.URIs, uri)
	}
	der, err := x509.CreateCertificate(rand.Reader, template, ca.cert, &key.PublicKey, ca.key)
	require.NoError(t, err)
	cert, err := x509.ParseCertificate(der)
	require.NoError(t, err)
	return cert
}

// caFile writes ca as a PEM bundle and returns its path.
func (ca testCA) caFile(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "client-ca.crt")
	require.NoError(t, os.WriteFile(path, ca.pem, 0600))
	return path
}

func TestNew(t *testing.T) {
	ca := newTestCA(t)
	caPath := ca.caFile(t)

	emptyBundle := filepath.Join(t.TempDir(), "empty.crt")
	require.NoError(t, os.WriteFile(emptyBundle, []byte("not a certificate"), 0600))

	tests := []struct {
		name      string
		config    Config
		wantError string
	}{
		{
			// The command line defaults an unset mode, so a mode that
			// arrives empty is a blank value someone supplied, and reading
			// it as DISABLED would open the routes by accident.
			name:      "empty mode",
			config:    Config{ClientCAFile: caPath},
			wantError: "authorization mode must be",
		},
		{
			name:   "audit with a client CA",
			config: Config{Mode: ModeAudit, ClientCAFile: caPath},
		},
		{
			name:   "enforce with an allowlist",
			config: Config{Mode: ModeEnforce, AllowedIdentities: []string{apiIdentity}, ClientCAFile: caPath},
		},
		{
			name:   "disabled builds no authorizer",
			config: Config{Mode: ModeDisabled},
		},
		{
			name:      "unknown mode",
			config:    Config{Mode: "enforce", ClientCAFile: caPath},
			wantError: "authorization mode must be",
		},
		{
			// Forgetting the CA must not quietly leave the routes open.
			name:      "audit without a client CA",
			config:    Config{Mode: ModeAudit},
			wantError: "AUDIT requires a client CA bundle",
		},

		{
			name:      "enforce without a client CA",
			config:    Config{Mode: ModeEnforce, AllowedIdentities: []string{apiIdentity}},
			wantError: "ENFORCE requires a client CA bundle",
		},
		{
			name:      "enforce without an allowlist",
			config:    Config{Mode: ModeEnforce, ClientCAFile: caPath},
			wantError: "requires at least one allowed SPIFFE identity",
		},
		{
			name:      "identity without a workload path",
			config:    Config{Mode: ModeAudit, ClientCAFile: caPath, AllowedIdentities: []string{"spiffe://nico.local"}},
			wantError: "invalid SPIFFE workload identity",
		},
		{
			name:      "identity that is not a SPIFFE URI",
			config:    Config{Mode: ModeAudit, ClientCAFile: caPath, AllowedIdentities: []string{"https://example.test/sa/api"}},
			wantError: "invalid SPIFFE workload identity",
		},
		{
			name:      "duplicate identity",
			config:    Config{Mode: ModeAudit, ClientCAFile: caPath, AllowedIdentities: []string{apiIdentity, apiIdentity}},
			wantError: "duplicate SPIFFE identity",
		},
		{
			name:      "unreadable client CA",
			config:    Config{Mode: ModeAudit, ClientCAFile: filepath.Join(t.TempDir(), "missing.crt")},
			wantError: "read client CA bundle",
		},
		{
			name:      "client CA without certificates",
			config:    Config{Mode: ModeAudit, ClientCAFile: emptyBundle},
			wantError: "contains no certificates",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			authorizer, err := New(tt.config)
			if tt.wantError != "" {
				assert.ErrorContains(t, err, tt.wantError)
				assert.Nil(t, authorizer)
				return
			}
			require.NoError(t, err)
			// A nil Authorizer without an error means DISABLED, which is
			// the only way to serve the routes unauthenticated. It
			// short-circuits before the allowlist and the CA are read, so
			// neither has to be usable.
			if tt.config.Mode == ModeDisabled {
				assert.Nil(t, authorizer)
				return
			}
			require.NotNil(t, authorizer)
			assert.NotEqual(t, ModeDisabled, authorizer.Mode())
		})
	}
}

// TestAuthorizer_Middleware checks each caller against both modes. AUDIT
// serves every caller, so only the status of an ENFORCE deployment
// distinguishes them.
func TestAuthorizer_Middleware(t *testing.T) {
	ca := newTestCA(t)
	otherCA := newTestCA(t)
	caPath := ca.caFile(t)

	tests := []struct {
		name string
		// cert is the client certificate presented, or nil for none.
		cert           *x509.Certificate
		wantEnforce    int
		wantIdentified bool
	}{
		{
			name:           "allowed identity",
			cert:           ca.client(t, clientOptions{uris: []string{apiIdentity}}),
			wantEnforce:    http.StatusOK,
			wantIdentified: true,
		},
		{
			name:        "identity outside the allowlist",
			cert:        ca.client(t, clientOptions{uris: []string{"spiffe://nico.local/nico-rest/sa/stranger"}}),
			wantEnforce: http.StatusForbidden,
		},
		{
			name:        "no client certificate",
			cert:        nil,
			wantEnforce: http.StatusUnauthorized,
		},
		{
			name:        "certificate from another CA",
			cert:        otherCA.client(t, clientOptions{uris: []string{apiIdentity}}),
			wantEnforce: http.StatusUnauthorized,
		},
		{
			name:        "certificate without a SPIFFE URI",
			cert:        ca.client(t, clientOptions{}),
			wantEnforce: http.StatusUnauthorized,
		},
		{
			name:        "expired certificate",
			cert:        ca.client(t, clientOptions{uris: []string{apiIdentity}, expired: true}),
			wantEnforce: http.StatusUnauthorized,
		},
		{
			name:        "certificate without client auth usage",
			cert:        ca.client(t, clientOptions{uris: []string{apiIdentity}, serverOnly: true}),
			wantEnforce: http.StatusUnauthorized,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			for _, mode := range []Mode{ModeAudit, ModeEnforce} {
				t.Run(string(mode), func(t *testing.T) {
					authorizer, err := New(Config{
						Mode:              mode,
						AllowedIdentities: []string{apiIdentity, workflowIdentity},
						ClientCAFile:      caPath,
					})
					require.NoError(t, err)

					served := false
					handler := authorizer.Middleware()(func(c echo.Context) error {
						served = true
						return c.NoContent(http.StatusOK)
					})

					req := httptest.NewRequest(http.MethodGet, "/v1/site/uuid", nil)
					if tt.cert != nil {
						req.TLS = &tls.ConnectionState{PeerCertificates: []*x509.Certificate{tt.cert}}
					}
					rec := httptest.NewRecorder()
					require.NoError(t, handler(echo.New().NewContext(req, rec)))

					if mode == ModeAudit {
						// Audit records the rejection but never withholds the response.
						assert.True(t, served, "audit mode must serve every caller")
						assert.Equal(t, http.StatusOK, rec.Code)
						return
					}
					assert.Equal(t, tt.wantEnforce, rec.Code)
					assert.Equal(t, tt.wantIdentified, served)
				})
			}
		})
	}
}
