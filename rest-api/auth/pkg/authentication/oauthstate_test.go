// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package authentication

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"golang.org/x/oauth2"

	"github.com/NVIDIA/infra-controller/rest-api/auth/pkg/config"
)

func TestKeycloakAuthService_OAuthState(t *testing.T) {
	const secret = "test-secret"
	const redirectURI = "http://localhost:3000/callback"

	service := &KeycloakAuthService{config: &config.KeycloakConfig{ClientSecret: secret}}
	codeVerifier := oauth2.GenerateVerifier()
	codeChallenge := oauth2.S256ChallengeFromVerifier(codeVerifier)

	generated, err := service.generateOAuthState(redirectURI, codeChallenge)
	require.NoError(t, err)
	generatedPayload, generatedSignature, ok := strings.Cut(generated, ".")
	require.True(t, ok)

	// sign builds a correctly signed state from an arbitrary payload.
	sign := func(payload oauthStatePayload) string {
		payloadBytes, merr := json.Marshal(payload)
		require.NoError(t, merr)
		return base64.RawURLEncoding.EncodeToString(payloadBytes) + "." +
			base64.RawURLEncoding.EncodeToString(signOAuthStatePayload(secret, payloadBytes))
	}
	validPayload := oauthStatePayload{
		ExpiresAt:     time.Now().Add(time.Minute).Unix(),
		Nonce:         "nonce",
		RedirectURI:   redirectURI,
		CodeChallenge: codeChallenge,
	}
	expired := validPayload
	expired.ExpiresAt = time.Now().Add(-time.Minute).Unix()
	noChallenge := validPayload
	noChallenge.CodeChallenge = ""

	// signedWithClientSecret signs a valid payload with the client secret itself instead of the
	// key derived from it.
	signedWithClientSecret := func() string {
		payloadBytes, merr := json.Marshal(validPayload)
		require.NoError(t, merr)
		mac := hmac.New(sha256.New, []byte(secret))
		_, _ = mac.Write(payloadBytes)
		return base64.RawURLEncoding.EncodeToString(payloadBytes) + "." + base64.RawURLEncoding.EncodeToString(mac.Sum(nil))
	}

	tests := []struct {
		name         string
		state        string
		redirectURI  string
		codeVerifier string
		wantErr      string
	}{
		{name: "generated state", state: generated, redirectURI: redirectURI, codeVerifier: codeVerifier},
		{name: "redirect URI mismatch", state: generated, redirectURI: "http://evil.example/callback", codeVerifier: codeVerifier, wantErr: "redirect URI mismatch"},
		{name: "code verifier from another login", state: generated, redirectURI: redirectURI, codeVerifier: oauth2.GenerateVerifier(), wantErr: "code verifier mismatch"},
		{name: "empty code verifier", state: generated, redirectURI: redirectURI, codeVerifier: "", wantErr: "code verifier mismatch"},
		{
			name:         "payload replaced under the original signature",
			state:        base64.RawURLEncoding.EncodeToString([]byte(`{"exp":9999999999,"nonce":"tampered","redirect_uri":"`+redirectURI+`","code_challenge":"`+codeChallenge+`"}`)) + "." + generatedSignature,
			redirectURI:  redirectURI,
			codeVerifier: codeVerifier,
			wantErr:      "state signature mismatch",
		},
		{name: "signed with the client secret instead of the derived key", state: signedWithClientSecret(), redirectURI: redirectURI, codeVerifier: codeVerifier, wantErr: "state signature mismatch"},
		{name: "expired", state: sign(expired), redirectURI: redirectURI, codeVerifier: codeVerifier, wantErr: "state expired"},
		{name: "no code challenge", state: sign(noChallenge), redirectURI: redirectURI, codeVerifier: codeVerifier, wantErr: "missing state code challenge"},
		{name: "no separator", state: generatedPayload, redirectURI: redirectURI, codeVerifier: codeVerifier, wantErr: "malformed state"},
		{name: "extra separators", state: generated + "." + strings.Repeat(".", 1024), redirectURI: redirectURI, codeVerifier: codeVerifier, wantErr: "malformed state"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := service.ValidateOAuthState(tt.state, tt.redirectURI, tt.codeVerifier)
			if tt.wantErr == "" {
				assert.NoError(t, err)
				return
			}
			assert.ErrorIs(t, err, ErrInvalidOAuthState)
			assert.ErrorContains(t, err, tt.wantErr)
		})
	}
}

// TestKeycloakAuthService_OAuthStateWithoutClientSecret pins that a missing client
// secret is reported as a server error, not as an invalid state from the caller,
// so the callback handler does not answer it with 400.
func TestKeycloakAuthService_OAuthStateWithoutClientSecret(t *testing.T) {
	service := &KeycloakAuthService{config: &config.KeycloakConfig{}}

	err := service.ValidateOAuthState("state", "http://localhost:3000/callback", oauth2.GenerateVerifier())
	require.ErrorContains(t, err, "client credentials not configured")
	assert.NotErrorIs(t, err, ErrInvalidOAuthState)
}

// TestKeycloakAuthService_OAuthStateOmitsEmail pins that the state, which the
// browser's callback URL carries, holds only the fields the validator reads.
func TestKeycloakAuthService_OAuthStateOmitsEmail(t *testing.T) {
	service := &KeycloakAuthService{config: &config.KeycloakConfig{ClientSecret: "test-secret"}}

	state, err := service.generateOAuthState("http://localhost:3000/callback", "challenge")
	require.NoError(t, err)
	encodedPayload, _, ok := strings.Cut(state, ".")
	require.True(t, ok)
	payloadBytes, err := base64.RawURLEncoding.DecodeString(encodedPayload)
	require.NoError(t, err)

	var fields map[string]any
	require.NoError(t, json.Unmarshal(payloadBytes, &fields))
	keys := make([]string, 0, len(fields))
	for key := range fields {
		keys = append(keys, key)
	}
	assert.ElementsMatch(t, []string{"exp", "nonce", "redirect_uri", "code_challenge"}, keys)
}
