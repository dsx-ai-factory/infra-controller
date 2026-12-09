// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sites

import (
	"crypto/tls"
	"crypto/x509"
	"fmt"
	"net/http"
	"os"

	"github.com/rs/zerolog/log"
	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	commontls "github.com/NVIDIA/infra-controller/rest-api/common/pkg/tls"
)

// ClientOptions configures how the shared client reaches Site Manager.
type ClientOptions struct {
	// CAPath is the CA bundle that signs Site Manager's serving certificate.
	// Empty leaves the endpoint unverified, which is how this client behaved
	// before Site Manager authenticated its callers.
	CAPath string

	// ClientCertPath and ClientKeyPath are the caller's own identity, whose
	// SPIFFE URI Site Manager authorizes. Both are required together, and
	// without them the client presents no identity, which Site Manager
	// accepts only while its authorization mode is AUDIT or DISABLED.
	ClientCertPath string
	ClientKeyPath  string
}

// Configured reports whether o asks for anything beyond the unverified
// default.
func (o ClientOptions) Configured() bool {
	return o.CAPath != "" || o.ClientCertPath != "" || o.ClientKeyPath != ""
}

// ConfigureClient points the shared Site Manager client at a verified endpoint
// and, when an identity is configured, makes it present that identity. It
// replaces the client's transport, so it has to run during startup, before
// anything calls Site Manager. The returned function releases the certificate
// watcher and idle connections and puts the client back as it was; callers
// defer it.
//
// Two guards come with the verified transport: a request that is not HTTPS
// is refused, and a redirect is returned with error.
//
// An empty o leaves the client unverified and unidentified.
func ConfigureClient(o ClientOptions) (func(), error) {
	if !o.Configured() {
		log.Warn().Msg("no Site Manager client TLS configured, calling it without verification or an identity")
		return func() {}, nil
	}
	if o.CAPath == "" {
		return nil, fmt.Errorf("a CA bundle path is required to verify Site Manager")
	}
	if (o.ClientCertPath == "") != (o.ClientKeyPath == "") {
		return nil, fmt.Errorf("both the client certificate and key paths are required to present an identity")
	}

	caPEM, err := os.ReadFile(o.CAPath)
	if err != nil {
		return nil, fmt.Errorf("read Site Manager CA bundle %q: %w", o.CAPath, err)
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(caPEM) {
		return nil, fmt.Errorf("the Site Manager CA bundle %q contains no certificates", o.CAPath)
	}

	tlsConfig := &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}
	release := func() {}
	if o.ClientCertPath != "" {
		// The caller's certificate is renewed in place, so the pair is
		// reloaded rather than read once.
		dynamic, dynErr := commontls.NewDynTLSCfg(o.ClientKeyPath, o.ClientCertPath, o.CAPath,
			commontls.NewLogrusBridge(log.Logger))
		if dynErr != nil {
			return nil, fmt.Errorf("configure the Site Manager client identity: %w", dynErr)
		}
		tlsConfig = dynamic.WithTLSCfg(tlsConfig).ClientCfg()
		release = dynamic.Close
		log.Info().Str("cert_path", o.ClientCertPath).Msg("presenting a client identity to Site Manager")
	} else {
		log.Warn().Msg("no client identity configured, Site Manager will see this caller as unidentified")
	}

	previousTransport := siteManagerClient.client.Transport
	previousCheckRedirect := siteManagerClient.client.CheckRedirect

	siteManagerClient.client.Transport = httpsOnlyTransport{base: newTransport(tlsConfig)}
	// Disallow redirects
	siteManagerClient.client.CheckRedirect = func(_ *http.Request, _ []*http.Request) error {
		return http.ErrUseLastResponse
	}

	return func() {
		release()
		siteManagerClient.client.CloseIdleConnections()
		siteManagerClient.client.Transport = previousTransport
		siteManagerClient.client.CheckRedirect = previousCheckRedirect
	}, nil
}

// httpsOnlyTransport refuses a request that is not HTTPS.
type httpsOnlyTransport struct {
	base http.RoundTripper
}

// RoundTrip implements http.RoundTripper as a wrapper that verifies the
// scheme before invoking the base.
func (t httpsOnlyTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	if req.URL.Scheme != "https" {
		// A RoundTripper owns the body of every request it is handed, including
		// one it refuses.
		if req.Body != nil {
			req.Body.Close()
		}
		return nil, fmt.Errorf("the Site Manager endpoint must use HTTPS, got scheme %q", req.URL.Scheme)
	}
	return t.base.RoundTrip(req)
}

// newTransport returns the traced transport every Site Manager request goes
// through, carrying trace context to Site Manager.
func newTransport(tlsConfig *tls.Config) http.RoundTripper {
	return otelhttp.NewTransport(&http.Transport{TLSClientConfig: tlsConfig},
		otelhttp.WithPropagators(cotel.Propagator()))
}
