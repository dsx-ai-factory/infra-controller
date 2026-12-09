// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sites

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// clientTestPKI is a CA with the files ConfigureClient reads: a bundle, and a
// keypair it signed. Further keypairs come from issue.
type clientTestPKI struct {
	caFile   string
	certFile string
	keyFile  string
	cert     tls.Certificate
	roots    *x509.CertPool

	dir    string
	caCert *x509.Certificate
	caKey  *ecdsa.PrivateKey
	serial int64
}

// newClientTestPKI writes a CA bundle and a keypair carrying identity as its
// SPIFFE URI. Both the test server and the client are signed by this CA, so
// the client verifies the server and the server can verify the client.
func newClientTestPKI(t *testing.T, identity string) clientTestPKI {
	t.Helper()

	caKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)
	caTemplate := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "Site Manager Test CA"},
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign,
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(time.Hour),
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTemplate, caTemplate, &caKey.PublicKey, caKey)
	require.NoError(t, err)
	caCert, err := x509.ParseCertificate(caDER)
	require.NoError(t, err)
	caPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: caDER})

	roots := x509.NewCertPool()
	require.True(t, roots.AppendCertsFromPEM(caPEM))

	dir := t.TempDir()
	pki := clientTestPKI{
		caFile: filepath.Join(dir, "ca.crt"),
		roots:  roots,
		dir:    dir,
		caCert: caCert,
		caKey:  caKey,
		serial: 1,
	}
	require.NoError(t, os.WriteFile(pki.caFile, caPEM, 0o600))

	pki.certFile, pki.keyFile, pki.cert = pki.issue(t, "tls", identity)
	return pki
}

// issue writes another keypair signed by the same CA, named after prefix and
// carrying identity as its SPIFFE URI. An empty identity leaves the URI out,
// which is how a certificate that cannot authenticate a caller is built.
func (p *clientTestPKI) issue(t *testing.T, prefix, identity string) (certFile, keyFile string, pair tls.Certificate) {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)
	p.serial++
	template := &x509.Certificate{
		SerialNumber: big.NewInt(p.serial),
		Subject:      pkix.Name{CommonName: prefix},
		DNSNames:     []string{"localhost"},
		// The test servers listen on a loopback address, which hostname
		// verification matches against the IP SANs rather than the names.
		IPAddresses: []net.IP{net.IPv4(127, 0, 0, 1), net.IPv6loopback},
		NotBefore:   time.Now().Add(-time.Hour),
		NotAfter:    time.Now().Add(time.Hour),
		KeyUsage:    x509.KeyUsageDigitalSignature,
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth, x509.ExtKeyUsageServerAuth},
	}
	if identity != "" {
		uri, parseErr := url.Parse(identity)
		require.NoError(t, parseErr)
		template.URIs = []*url.URL{uri}
	}
	der, err := x509.CreateCertificate(rand.Reader, template, p.caCert, &key.PublicKey, p.caKey)
	require.NoError(t, err)
	keyDER, err := x509.MarshalECPrivateKey(key)
	require.NoError(t, err)

	certPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})
	keyPEM := pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER})
	pair, err = tls.X509KeyPair(certPEM, keyPEM)
	require.NoError(t, err)

	certFile = filepath.Join(p.dir, prefix+".crt")
	keyFile = filepath.Join(p.dir, prefix+".key")
	require.NoError(t, os.WriteFile(certFile, certPEM, 0o600))
	require.NoError(t, os.WriteFile(keyFile, keyPEM, 0o600))
	return certFile, keyFile, pair
}

// restoreClient puts the package client back after a test replaces it,
// because ConfigureClient mutates shared state. The cleanup it returns does
// the same, so this covers the tests that never reach it.
func restoreClient(t *testing.T) {
	t.Helper()

	previousTransport := siteManagerClient.client.Transport
	previousCheckRedirect := siteManagerClient.client.CheckRedirect
	t.Cleanup(func() {
		siteManagerClient.client.Transport = previousTransport
		siteManagerClient.client.CheckRedirect = previousCheckRedirect
	})
}

func TestClientOptions_Configured(t *testing.T) {
	tests := []struct {
		name    string
		options ClientOptions
		want    bool
	}{
		{
			name: "nothing set",
		},
		{
			name:    "only a CA",
			options: ClientOptions{CAPath: "/etc/site-manager-ca/ca.crt"},
			want:    true,
		},
		{
			name:    "only a certificate",
			options: ClientOptions{ClientCertPath: "/etc/tls/tls.crt"},
			want:    true,
		},
		{
			name:    "only a key",
			options: ClientOptions{ClientKeyPath: "/etc/tls/tls.key"},
			want:    true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.want, tt.options.Configured())
		})
	}
}

func TestConfigureClient(t *testing.T) {
	pki := newClientTestPKI(t, callerIdentity)

	emptyBundle := filepath.Join(t.TempDir(), "empty.crt")
	require.NoError(t, os.WriteFile(emptyBundle, []byte("not a certificate"), 0o600))

	tests := []struct {
		name      string
		options   ClientOptions
		wantError string
	}{
		{
			// Leaves the client as it was, for a deployment with no identity.
			name: "unconfigured",
		},
		{
			name:    "verified endpoint without an identity",
			options: ClientOptions{CAPath: pki.caFile},
		},
		{
			name: "verified endpoint with an identity",
			options: ClientOptions{
				CAPath:         pki.caFile,
				ClientCertPath: pki.certFile,
				ClientKeyPath:  pki.keyFile,
			},
		},
		{
			// Without a CA the endpoint is unverifiable, so an identity alone
			// is not a usable configuration.
			name:      "identity without a CA",
			options:   ClientOptions{ClientCertPath: pki.certFile, ClientKeyPath: pki.keyFile},
			wantError: "a CA bundle path is required",
		},
		{
			name:      "certificate without a key",
			options:   ClientOptions{CAPath: pki.caFile, ClientCertPath: pki.certFile},
			wantError: "both the client certificate and key paths are required",
		},
		{
			name:      "key without a certificate",
			options:   ClientOptions{CAPath: pki.caFile, ClientKeyPath: pki.keyFile},
			wantError: "both the client certificate and key paths are required",
		},
		{
			name:      "unreadable CA bundle",
			options:   ClientOptions{CAPath: filepath.Join(t.TempDir(), "missing.crt")},
			wantError: "read Site Manager CA bundle",
		},
		{
			name:      "CA bundle without certificates",
			options:   ClientOptions{CAPath: emptyBundle},
			wantError: "contains no certificates",
		},
		{
			name: "unreadable identity",
			options: ClientOptions{
				CAPath:         pki.caFile,
				ClientCertPath: filepath.Join(t.TempDir(), "missing.crt"),
				ClientKeyPath:  pki.keyFile,
			},
			wantError: "configure the Site Manager client identity",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			restoreClient(t)

			release, err := ConfigureClient(tt.options)
			if tt.wantError != "" {
				assert.ErrorContains(t, err, tt.wantError)
				assert.Nil(t, release)
				return
			}
			require.NoError(t, err)
			require.NotNil(t, release)
			release()
		})
	}

	// Driving a real request through the configured client is the only place
	// the TLS settings take effect.
	t.Run("presents its identity to the endpoint", func(t *testing.T) {
		var presented []string
		server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			presented = nil
			for _, cert := range r.TLS.PeerCertificates {
				for _, uri := range cert.URIs {
					presented = append(presented, uri.String())
				}
			}
			w.WriteHeader(http.StatusOK)
		}))
		server.TLS = &tls.Config{
			Certificates: []tls.Certificate{pki.cert},
			// Mirrors Site Manager, which requests a certificate without
			// requiring one so unidentified callers still complete a handshake.
			ClientAuth: tls.RequestClientCert,
			ClientCAs:  pki.roots,
			MinVersion: tls.VersionTLS12,
		}
		server.StartTLS()
		defer server.Close()

		restoreClient(t)
		release, err := ConfigureClient(ClientOptions{
			CAPath:         pki.caFile,
			ClientCertPath: pki.certFile,
			ClientKeyPath:  pki.keyFile,
		})
		require.NoError(t, err)
		defer release()

		req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, server.URL, nil)
		require.NoError(t, err)
		_, err = siteManagerClient.request(req, zerolog.Nop())
		require.NoError(t, err, "the configured client must verify this server")

		assert.Equal(t, []string{callerIdentity}, presented, "Site Manager must see the caller's SPIFFE identity")
	})

	// Pointing the client at a server signed by a CA its bundle does not
	// contain proves verification is really on.
	t.Run("rejects an endpoint it cannot verify", func(t *testing.T) {
		other := newClientTestPKI(t, "")

		server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.WriteHeader(http.StatusOK)
		}))
		server.TLS = &tls.Config{Certificates: []tls.Certificate{other.cert}, MinVersion: tls.VersionTLS12}
		server.StartTLS()
		defer server.Close()

		restoreClient(t)
		release, err := ConfigureClient(ClientOptions{
			CAPath:         pki.caFile,
			ClientCertPath: pki.certFile,
			ClientKeyPath:  pki.keyFile,
		})
		require.NoError(t, err)
		defer release()

		req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, server.URL, nil)
		require.NoError(t, err)
		_, err = siteManagerClient.request(req, zerolog.Nop())
		assert.ErrorContains(t, err, "certificate signed by unknown authority")
	})

	// The CA bundle and the identity only take effect in a handshake, so a
	// plaintext endpoint would reach Site Manager with neither.
	t.Run("refuses a plaintext endpoint", func(t *testing.T) {
		var reached bool
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			reached = true
			w.WriteHeader(http.StatusOK)
		}))
		defer server.Close()

		restoreClient(t)
		release, err := ConfigureClient(ClientOptions{
			CAPath:         pki.caFile,
			ClientCertPath: pki.certFile,
			ClientKeyPath:  pki.keyFile,
		})
		require.NoError(t, err)
		defer release()

		req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, server.URL, strings.NewReader("{}"))
		require.NoError(t, err)
		_, err = siteManagerClient.request(req, zerolog.Nop())
		assert.ErrorContains(t, err, "endpoint must use HTTPS")
		assert.False(t, reached, "the request must not leave the client")
	})

	// Following one would present this caller's identity to whatever host the
	// endpoint named, so the redirect is surfaced as the status it is.
	t.Run("does not follow a redirect", func(t *testing.T) {
		var paths []string
		server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			paths = append(paths, r.URL.Path)
			if r.URL.Path != "/elsewhere" {
				http.Redirect(w, r, "/elsewhere", http.StatusFound)
				return
			}
			w.WriteHeader(http.StatusOK)
		}))
		server.TLS = &tls.Config{Certificates: []tls.Certificate{pki.cert}, MinVersion: tls.VersionTLS12}
		server.StartTLS()
		defer server.Close()

		restoreClient(t)
		release, err := ConfigureClient(ClientOptions{
			CAPath:         pki.caFile,
			ClientCertPath: pki.certFile,
			ClientKeyPath:  pki.keyFile,
		})
		require.NoError(t, err)
		defer release()

		req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, server.URL, nil)
		require.NoError(t, err)
		_, err = siteManagerClient.request(req, zerolog.Nop())
		assert.ErrorContains(t, err, "status: 302")
		assert.Equal(t, []string{"/"}, paths, "the redirect must not be followed")
	})

	// The client is shared, so a configured one that is released has to leave
	// the next caller what it found.
	t.Run("puts the client back when released", func(t *testing.T) {
		restoreClient(t)

		transport := siteManagerClient.client.Transport
		release, err := ConfigureClient(ClientOptions{CAPath: pki.caFile})
		require.NoError(t, err)
		require.IsType(t, httpsOnlyTransport{}, siteManagerClient.client.Transport)
		require.NotNil(t, siteManagerClient.client.CheckRedirect)

		release()
		assert.Equal(t, transport, siteManagerClient.client.Transport)
		assert.Nil(t, siteManagerClient.client.CheckRedirect)
	})
}
