// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package authentication

import (
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"golang.org/x/oauth2"
)

const oauthStateTTL = 15 * time.Minute

var (
	// ErrInvalidOAuthState is returned when an OAuth state parameter fails validation.
	ErrInvalidOAuthState = errors.New("invalid oauth state")
)

// oauthStatePayload is echoed back in the browser's callback URL, so it must not
// carry anything identifying the user.
type oauthStatePayload struct {
	ExpiresAt     int64  `json:"exp"`
	Nonce         string `json:"nonce"`
	RedirectURI   string `json:"redirect_uri"`
	CodeChallenge string `json:"code_challenge"`
}

// generateOAuthState creates a signed OAuth state value bound to the login
// request's redirect URI and PKCE S256 code challenge.
func (k *KeycloakAuthService) generateOAuthState(redirectURI, codeChallenge string) (string, error) {
	if k.config.ClientSecret == "" {
		return "", fmt.Errorf("client credentials not configured")
	}

	nonceBytes := make([]byte, 16)
	_, err := rand.Read(nonceBytes)
	if err != nil {
		return "", fmt.Errorf("failed to generate oauth state nonce: %w", err)
	}

	payload := oauthStatePayload{
		ExpiresAt:     time.Now().Add(oauthStateTTL).Unix(),
		Nonce:         base64.RawURLEncoding.EncodeToString(nonceBytes),
		RedirectURI:   redirectURI,
		CodeChallenge: codeChallenge,
	}

	payloadBytes, err := json.Marshal(payload)
	if err != nil {
		return "", fmt.Errorf("failed to marshal oauth state payload: %w", err)
	}

	signature := signOAuthStatePayload(k.config.ClientSecret, payloadBytes)
	encodedPayload := base64.RawURLEncoding.EncodeToString(payloadBytes)
	encodedSignature := base64.RawURLEncoding.EncodeToString(signature)

	return encodedPayload + "." + encodedSignature, nil
}

// ValidateOAuthState verifies that the state was issued by this service and
// matches the callback. The code verifier must hash to the challenge signed
// into the state at login, which ties the callback to the caller that holds
// the verifier even when the realm does not require PKCE.
func (k *KeycloakAuthService) ValidateOAuthState(state, redirectURI, codeVerifier string) error {
	if k.config.ClientSecret == "" {
		return fmt.Errorf("client credentials not configured")
	}

	payload, err := parseAndVerifyOAuthState(k.config.ClientSecret, state)
	if err != nil {
		return err
	}

	if time.Now().Unix() > payload.ExpiresAt {
		return fmt.Errorf("%w: state expired", ErrInvalidOAuthState)
	}

	if payload.RedirectURI != redirectURI {
		return fmt.Errorf("%w: redirect URI mismatch", ErrInvalidOAuthState)
	}

	codeChallenge := oauth2.S256ChallengeFromVerifier(codeVerifier)
	if subtle.ConstantTimeCompare([]byte(codeChallenge), []byte(payload.CodeChallenge)) != 1 {
		return fmt.Errorf("%w: code verifier mismatch", ErrInvalidOAuthState)
	}

	return nil
}

func parseAndVerifyOAuthState(secret, state string) (*oauthStatePayload, error) {
	// Bound the split so a malformed state cannot allocate one entry per dot.
	parts := strings.SplitN(state, ".", 3)
	if len(parts) != 2 {
		return nil, fmt.Errorf("%w: malformed state", ErrInvalidOAuthState)
	}

	payloadBytes, err := base64.RawURLEncoding.DecodeString(parts[0])
	if err != nil {
		return nil, fmt.Errorf("%w: malformed state payload", ErrInvalidOAuthState)
	}

	signature, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, fmt.Errorf("%w: malformed state signature", ErrInvalidOAuthState)
	}

	expectedSignature := signOAuthStatePayload(secret, payloadBytes)
	if !hmac.Equal(signature, expectedSignature) {
		return nil, fmt.Errorf("%w: state signature mismatch", ErrInvalidOAuthState)
	}

	var payload oauthStatePayload
	err = json.Unmarshal(payloadBytes, &payload)
	if err != nil {
		return nil, fmt.Errorf("%w: malformed state payload", ErrInvalidOAuthState)
	}

	if payload.Nonce == "" {
		return nil, fmt.Errorf("%w: missing state nonce", ErrInvalidOAuthState)
	}

	if payload.CodeChallenge == "" {
		return nil, fmt.Errorf("%w: missing state code challenge", ErrInvalidOAuthState)
	}

	return &payload, nil
}

// oauthStateKeyLabel names the purpose of the state signing key. The key is derived from the
// client secret, so the credential Keycloak authenticates this client with never signs a state
// directly. Rotating the client secret still invalidates states issued before the rotation.
const oauthStateKeyLabel = "nico-oauth-state-v1"

func signOAuthStatePayload(secret string, payload []byte) []byte {
	keyMac := hmac.New(sha256.New, []byte(secret))
	_, _ = keyMac.Write([]byte(oauthStateKeyLabel))

	mac := hmac.New(sha256.New, keyMac.Sum(nil))
	_, _ = mac.Write(payload)
	return mac.Sum(nil)
}
