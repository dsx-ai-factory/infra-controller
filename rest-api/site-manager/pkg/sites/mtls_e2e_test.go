// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sites

import (
	"context"
	"fmt"
	"net/http"
	"sync/atomic"
	"testing"
	"time"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/site-manager/internal/authz"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/internal/server"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/api"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/types"
)

// The two ends of the mTLS handshake are built by separate code that no other
// test runs together: ServeTLS decides what the listener asks of a caller,
// ConfigureClient decides what the caller offers, and the authorizer reads
// whatever survives. Each is covered on its own against a hand-built peer, so
// a disagreement between them passes every one of those tests. The tests here
// run the production listener, the production client and the production route
// table against each other over a real socket.

const (
	callerIdentity   = "spiffe://nico.local/nico-rest/sa/nico-rest-api"
	strangerIdentity = "spiffe://nico.local/nico-rest/sa/stranger"
)

// servers counts the listeners started so far, so each gets its own metrics
// namespace. The metrics middleware registers with the default Prometheus
// registry and panics on a duplicate.
var servers atomic.Uint64

// stubHandler answers for a Site route without a Kubernetes backend. The Get
// route returns a parseable Site, because GetSiteOTP reads the body.
type stubHandler struct {
	name string
}

func (h stubHandler) Handle(c echo.Context) error {
	if h.name == api.GetSiteRouteName {
		expiry := time.Now().Add(time.Hour)
		return c.JSON(http.StatusOK, types.SiteGetResponse{
			SiteUUID:  c.Param("uuid"),
			OTP:       "an-otp",
			OTPExpiry: &expiry,
		})
	}
	return c.JSON(http.StatusOK, struct{}{})
}

// stubbedSiteRoutes is the production Site route table with its handlers
// replaced. Keeping the real paths, methods and RequireIdentity flags is the
// point: the client resolves the same paths by name, so a route the client
// and server disagree about fails here.
func stubbedSiteRoutes() []api.Route {
	routes := api.NewSiteRoutes(nil, 0, nil)
	for i := range routes {
		routes[i].Handler = stubHandler{name: routes[i].Name}
	}
	return routes
}

// startSiteManager serves the Site routes over TLS on a loopback port, gated
// by the real authorizer that manager.go builds for c. It returns the
// endpoint the client functions take, which is the create Site route's URL.
func startSiteManager(t *testing.T, pki clientTestPKI, c authz.Config) string {
	t.Helper()

	identity, err := siteRouteIdentity(c)
	require.NoError(t, err)

	namespace := fmt.Sprintf("site_manager_e2e_%d", servers.Add(1))
	e := server.InitSiteManagerServer(namespace, api.NewSystemRoutes("test"), stubbedSiteRoutes(), identity)

	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)

	listener, err := server.ServeTLS(ctx, e, "127.0.0.1:0", pki.certFile, pki.keyFile)
	require.NoError(t, err)
	t.Cleanup(func() { _ = listener.Close() })

	return fmt.Sprintf("https://%s/v1/site", listener.Addr())
}

// configureCaller points the package client at Site Manager with the identity
// in certFile, or with none when it is empty.
func configureCaller(t *testing.T, caFile, certFile, keyFile string) {
	t.Helper()

	restoreClient(t)
	release, err := ConfigureClient(ClientOptions{
		CAPath:         caFile,
		ClientCertPath: certFile,
		ClientKeyPath:  keyFile,
	})
	require.NoError(t, err)
	t.Cleanup(release)
}

func TestEndToEndMTLS(t *testing.T) {
	// Every combination of mode and caller that a rollout passes through,
	// driven through the client functions against the listener.
	authorization := []struct {
		name string
		mode authz.Mode
		// identity is the SPIFFE URI in the caller's certificate. Empty
		// presents no certificate at all.
		identity string
		// untrusted signs the caller with a CA the listener does not have.
		untrusted bool
		// wantError is the substring the client surfaces, empty when the
		// call must succeed.
		wantError string
	}{
		{
			name:     "enforce serves an allowed caller",
			mode:     authz.ModeEnforce,
			identity: callerIdentity,
		},
		{
			// The caller proved an identity, it is just not on the list.
			name:      "enforce rejects an unlisted caller",
			mode:      authz.ModeEnforce,
			identity:  strangerIdentity,
			wantError: "status: 403",
		},
		{
			// The listener only requests a certificate, so this reaches the
			// middleware as a handshake with no peer certificates rather
			// than as a handshake failure.
			name:      "enforce rejects a caller with no identity",
			mode:      authz.ModeEnforce,
			wantError: "status: 401",
		},
		{
			name:      "enforce rejects a caller signed by another CA",
			mode:      authz.ModeEnforce,
			identity:  callerIdentity,
			untrusted: true,
			wantError: "status: 401",
		},
		{
			// Audit is the state a rollout sits in while it learns who
			// calls, so it must turn nobody away.
			name:     "audit serves an unlisted caller",
			mode:     authz.ModeAudit,
			identity: strangerIdentity,
		},
		{
			name: "audit serves a caller with no identity",
			mode: authz.ModeAudit,
		},
		{
			// How Site Manager behaved before callers had identities.
			name: "disabled serves a caller with no identity",
			mode: authz.ModeDisabled,
		},
	}

	for _, tt := range authorization {
		t.Run(tt.name, func(t *testing.T) {
			pki := newClientTestPKI(t, "")

			config := authz.Config{Mode: tt.mode, AllowedIdentities: []string{callerIdentity}}
			if tt.mode != authz.ModeDisabled {
				config.ClientCAFile = pki.caFile
			}
			endpoint := startSiteManager(t, pki, config)

			var certFile, keyFile string
			if tt.identity != "" {
				signer := &pki
				if tt.untrusted {
					other := newClientTestPKI(t, "")
					signer = &other
				}
				certFile, keyFile, _ = signer.issue(t, "caller", tt.identity)
			}
			// The CA always comes from pki, so the caller verifies Site
			// Manager even when its own certificate is signed elsewhere.
			configureCaller(t, pki.caFile, certFile, keyFile)

			err := CreateSite(t.Context(), zerolog.Nop(), "a-uuid", "a-site", "a-provider", "an-org", endpoint)
			if tt.wantError != "" {
				assert.ErrorContains(t, err, tt.wantError)
				return
			}
			assert.NoError(t, err)
		})
	}

	// Calling every administrative route the way the API and workflow
	// services do is the only check that the paths the client resolves by
	// name are the paths the listener registered.
	t.Run("serves every administrative route", func(t *testing.T) {
		pki := newClientTestPKI(t, "")
		endpoint := startSiteManager(t, pki, authz.Config{
			Mode:              authz.ModeEnforce,
			AllowedIdentities: []string{callerIdentity},
			ClientCAFile:      pki.caFile,
		})

		certFile, keyFile, _ := pki.issue(t, "caller", callerIdentity)
		configureCaller(t, pki.caFile, certFile, keyFile)

		ctx, logger := t.Context(), zerolog.Nop()

		require.NoError(t, CreateSite(ctx, logger, "a-uuid", "a-site", "a-provider", "an-org", endpoint))

		otp, expiry, err := GetSiteOTP(ctx, logger, "a-uuid", endpoint)
		require.NoError(t, err)
		assert.Equal(t, "an-otp", *otp)
		assert.NotNil(t, expiry)

		assert.NoError(t, RollSite(ctx, logger, "a-uuid", "a-site", endpoint))
		assert.NoError(t, DeleteSite(ctx, logger, "a-uuid", endpoint))
	})

	// A Site must still bootstrap with only its OTP while the administrative
	// routes are enforced on the same listener.
	t.Run("keeps the credentials route open to OTP callers", func(t *testing.T) {
		pki := newClientTestPKI(t, "")
		endpoint := startSiteManager(t, pki, authz.Config{
			Mode:              authz.ModeEnforce,
			AllowedIdentities: []string{callerIdentity},
			ClientCAFile:      pki.caFile,
		})

		// No client certificate, which is all a Site bootstrapping itself has.
		configureCaller(t, pki.caFile, "", "")

		credsURL := siteManagerClient.GetSiteURL(endpoint, api.CreateSiteCredsRouteName)
		req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, credsURL, http.NoBody)
		require.NoError(t, err)
		_, err = siteManagerClient.request(req, zerolog.Nop())
		assert.NoError(t, err, "the credentials route must stay open to OTP callers")

		// The same caller on an administrative route is turned away, so the
		// route is open rather than the listener.
		err = CreateSite(t.Context(), zerolog.Nop(), "a-uuid", "a-site", "a-provider", "an-org", endpoint)
		assert.ErrorContains(t, err, "status: 401")
	})

	// Pointing the client at the real listener with a bundle that does not
	// sign it proves a listener serving an unexpected certificate is refused
	// rather than trusted.
	t.Run("refuses a listener it cannot verify", func(t *testing.T) {
		pki := newClientTestPKI(t, "")
		endpoint := startSiteManager(t, pki, authz.Config{Mode: authz.ModeDisabled})

		other := newClientTestPKI(t, "")
		certFile, keyFile, _ := other.issue(t, "caller", callerIdentity)
		configureCaller(t, other.caFile, certFile, keyFile)

		err := CreateSite(t.Context(), zerolog.Nop(), "a-uuid", "a-site", "a-provider", "an-org", endpoint)
		assert.ErrorContains(t, err, "certificate signed by unknown authority")
	})
}
