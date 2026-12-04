// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package authz authenticates Site Manager's administrative callers by the
// SPIFFE workload identity in their client certificate. The bootstrap route
// that hands out Site credentials is authenticated by its OTP instead, so it
// is never gated on an identity.
package authz

import (
	"crypto/x509"
	"fmt"
	"net/http"
	"os"
	"strings"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog/log"
	"github.com/spiffe/go-spiffe/v2/spiffeid"
	"github.com/spiffe/go-spiffe/v2/svid/x509svid"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

// Mode decides what happens to a caller that fails authorization.
type Mode string

const (
	// ModeDisabled serves the administrative routes to anyone, i.e. no auth
	ModeDisabled Mode = "DISABLED"

	// ModeAudit logs the rejection and still serves the request, consistent
	// with an audit model
	ModeAudit Mode = "AUDIT"

	// ModeEnforce rejects the caller that fails.
	ModeEnforce Mode = "ENFORCE"
)

// unidentified stands in for the caller's identity in logs when no identity
// could be read from its certificate.
const unidentified = "unidentified"

// Config configures the identities allowed to reach the administrative
// routes.
type Config struct {
	// Mode is ModeDisabled, ModeAudit or ModeEnforce.
	Mode Mode

	// AllowedIdentities are the exact SPIFFE workload URIs that may call the
	// administrative routes. ModeEnforce requires at least one.
	AllowedIdentities []string

	// ClientCAFile is the CA bundle that signs the callers' certificates.
	// Every mode but ModeDisabled requires it, because without it there is
	// nothing to verify a caller against.
	ClientCAFile string
}

// mode returns the mode c names, which has to be one of the three.
func (c Config) mode() (Mode, error) {
	mode := Mode(strings.TrimSpace(string(c.Mode)))
	switch mode {
	case ModeDisabled, ModeAudit, ModeEnforce:
		return mode, nil
	}
	return "", fmt.Errorf("authorization mode must be %q, %q or %q, got %q", ModeDisabled, ModeAudit, ModeEnforce, c.Mode)
}

// Authorizer verifies a caller's certificate chain and checks the SPIFFE
// identity it carries against an exact allowlist.
type Authorizer struct {
	mode    Mode
	allowed map[string]struct{}
	roots   *x509.CertPool
}

// New returns the Authorizer for c, or a nil Authorizer when c names
// ModeDisabled, which leaves the administrative routes unauthenticated. The
// caller certificate CA is read once, so rotating that CA needs a restart.
func New(c Config) (*Authorizer, error) {
	mode, err := c.mode()
	if err != nil {
		return nil, err
	}
	if mode == ModeDisabled {
		return nil, nil
	}
	if strings.TrimSpace(c.ClientCAFile) == "" {
		return nil, fmt.Errorf("%s requires a client CA bundle to authenticate callers, or %s to serve them unauthenticated", mode, ModeDisabled)
	}
	if mode == ModeEnforce && len(c.AllowedIdentities) == 0 {
		return nil, fmt.Errorf("%s requires at least one allowed SPIFFE identity", ModeEnforce)
	}

	allowed := make(map[string]struct{}, len(c.AllowedIdentities))
	for _, identity := range c.AllowedIdentities {
		id, err := spiffeid.FromString(identity)
		if err != nil || id.Path() == "" || id.String() != identity {
			return nil, fmt.Errorf("invalid SPIFFE workload identity %q", identity)
		}
		_, exists := allowed[identity]
		if exists {
			return nil, fmt.Errorf("duplicate SPIFFE identity %q", identity)
		}
		allowed[identity] = struct{}{}
	}

	bundle, err := os.ReadFile(c.ClientCAFile)
	if err != nil {
		return nil, fmt.Errorf("read client CA bundle %q: %w", c.ClientCAFile, err)
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(bundle) {
		return nil, fmt.Errorf("the client CA bundle %q contains no certificates", c.ClientCAFile)
	}

	return &Authorizer{mode: mode, allowed: allowed, roots: roots}, nil
}

// Mode returns the mode the Config named, trimmed.
func (a *Authorizer) Mode() Mode {
	return a.mode
}

// identity verifies the caller's chain and returns the SPIFFE ID it carries.
func (a *Authorizer) identity(r *http.Request) (string, error) {
	if r.TLS == nil || len(r.TLS.PeerCertificates) == 0 {
		return "", fmt.Errorf("client certificate is missing")
	}

	// The listener only requests a client certificate, so the chain is
	// verified here rather than during the handshake.
	intermediates := x509.NewCertPool()
	for _, cert := range r.TLS.PeerCertificates[1:] {
		intermediates.AddCert(cert)
	}
	leaf := r.TLS.PeerCertificates[0]
	_, err := leaf.Verify(x509.VerifyOptions{
		Roots:         a.roots,
		Intermediates: intermediates,
		KeyUsages:     []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth},
	})
	if err != nil {
		return "", fmt.Errorf("verify client certificate: %w", err)
	}

	id, err := x509svid.IDFromCert(leaf)
	if err != nil || id.Path() == "" {
		return "", fmt.Errorf("client certificate requires one SPIFFE workload URI")
	}
	return id.String(), nil
}

// Middleware authenticates the caller of the routes it wraps. ModeAudit
// serves the request whatever the outcome, so it only records what ModeEnforce
// would have rejected.
func (a *Authorizer) Middleware() echo.MiddlewareFunc {
	return func(next echo.HandlerFunc) echo.HandlerFunc {
		return func(c echo.Context) error {
			identity, err := a.identity(c.Request())

			status := http.StatusUnauthorized
			message := "A trusted client certificate is required"
			reason := ""
			switch {
			case err != nil:
				reason = err.Error()
			default:
				_, ok := a.allowed[identity]
				if !ok {
					status = http.StatusForbidden
					message = "SPIFFE identity is not allowed"
					reason = "SPIFFE identity is not allowed"
				}
			}

			if reason == "" {
				// Recorded on every call, because the request log carries no
				// identity and an audit rollout needs to see who got through
				// as well as who did not.
				log.Info().
					Str("route", c.Path()).
					Str("authorization_mode", string(a.mode)).
					Str("service_identity", identity).
					Msg("Site Manager authorization allowed caller")
				return next(c)
			}

			if identity == "" {
				identity = unidentified
			}
			log.Warn().
				Str("route", c.Path()).
				Str("authorization_mode", string(a.mode)).
				Str("service_identity", identity).
				Str("rejection_reason", reason).
				Msg("Site Manager authorization rejected caller")

			if a.mode == ModeEnforce {
				return cutil.NewAPIErrorResponse(c, status, message, nil)
			}
			return next(c)
		}
	}
}
