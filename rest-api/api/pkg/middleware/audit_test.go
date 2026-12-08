// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package middleware

import (
	"testing"

	"github.com/stretchr/testify/assert"
)

func TestObfuscateRequestBody(t *testing.T) {
	tests := []struct {
		name string
		body interface{}
		want interface{}
	}{
		{
			name: "obfuscates authenticationData and preserves non-secret fields",
			body: map[string]interface{}{
				"siteId":                    "site-1",
				"downloadCredentials":       map[string]interface{}{"shared": "download-value"},
				"deviceCredentialOverrides": map[string]interface{}{"bmc": map[string]interface{}{"username": "operator", "password": "device-value"}},
				"authenticationData": map[string]interface{}{
					"shared": "download-token",
				},
			},
			want: map[string]interface{}{
				"siteId":                    "site-1",
				"authenticationData":        auditObfuscatedValue,
				"downloadCredentials":       auditObfuscatedValue,
				"deviceCredentialOverrides": auditObfuscatedValue,
			},
		},
		{
			// Regression: the BMC credential password field must never be
			// persisted in plaintext in the audit body. It is not redacted by
			// the handler's Temporal-payload redaction, which is a separate path.
			name: "obfuscates BMC credential password",
			body: map[string]interface{}{
				"siteId":             "site-1",
				"kind":               "SiteWideRoot",
				"password":           "synthetic-secret",
				"defaultBmcPassword": "synthetic-default",
			},
			want: map[string]interface{}{
				"siteId":             "site-1",
				"kind":               "SiteWideRoot",
				"password":           auditObfuscatedValue,
				"defaultBmcPassword": auditObfuscatedValue,
			},
		},
		{
			name: "obfuscates credential fields case-insensitively",
			body: map[string]interface{}{
				"DefaultBmcPassword": "synthetic-default",
				"CLIENTSECRET":       "synthetic-secret",
				"clientSecret":       "synthetic-second-secret",
			},
			want: map[string]interface{}{
				"DefaultBmcPassword": auditObfuscatedValue,
				"CLIENTSECRET":       auditObfuscatedValue,
				"clientSecret":       auditObfuscatedValue,
			},
		},
		{
			// The PKCE verifier redeems an authorization code, so the callback
			// body must not persist it.
			name: "obfuscates the auth callback codeVerifier",
			body: map[string]interface{}{
				"code":         "synthetic-code",
				"codeVerifier": "synthetic-verifier",
			},
			want: map[string]interface{}{
				"code":         "synthetic-code",
				"codeVerifier": auditObfuscatedValue,
			},
		},
		{
			// Regression: the expected-switch NVOS password field must never be
			// persisted in plaintext in the audit body.
			name: "obfuscates expected switch nvOsPassword",
			body: map[string]interface{}{
				"nvOsUsername": "admin",
				"nvOsPassword": "synthetic-secret",
			},
			want: map[string]interface{}{
				"nvOsUsername": "admin",
				"nvOsPassword": auditObfuscatedValue,
			},
		},
		{
			name: "obfuscates image authentication token",
			body: map[string]interface{}{
				"imageAuthType":  "Bearer",
				"imageAuthToken": "synthetic-token",
			},
			want: map[string]interface{}{
				"imageAuthType":  "Bearer",
				"imageAuthToken": auditObfuscatedValue,
			},
		},
		{
			name: "obfuscates authentication token nested in an array",
			body: []interface{}{
				map[string]interface{}{
					"name":      "first",
					"authToken": "synthetic-token",
				},
			},
			want: []interface{}{
				map[string]interface{}{
					"name":      "first",
					"authToken": auditObfuscatedValue,
				},
			},
		},
		{
			name: "obfuscates tenant identity client secret",
			body: map[string]interface{}{
				"clientSecretBasic": map[string]interface{}{
					"clientId":     "client-1",
					"clientSecret": "synthetic-secret",
				},
			},
			want: map[string]interface{}{
				"clientSecretBasic": map[string]interface{}{
					"clientId":     "client-1",
					"clientSecret": auditObfuscatedValue,
				},
			},
		},
		{
			name: "obfuscates sensitive fields nested in arrays and objects",
			body: []interface{}{
				map[string]interface{}{
					"name": "first",
					"credentials": map[string]interface{}{
						"password": "synthetic-secret",
					},
				},
			},
			want: []interface{}{
				map[string]interface{}{
					"name": "first",
					"credentials": map[string]interface{}{
						"password": auditObfuscatedValue,
					},
				},
			},
		},
		{
			// Regression: host firmware artifact and upgrade script URLs can
			// carry credentials, which must not reach the audit body.
			name: "redacts credentials in firmware artifact and upgrade script URLs",
			body: map[string]interface{}{
				"components": []interface{}{
					map[string]interface{}{
						"type": "Drive",
						"firmware": []interface{}{
							map[string]interface{}{
								"artifacts": []interface{}{
									map[string]interface{}{
										"url":    "https://user:synthetic-pass@fw.example.invalid/et07.lod?token=synthetic#frag",
										"sha256": "abc",
									},
									map[string]interface{}{"url": "https://fw.example.invalid/plain.bin"},
								},
								"upgradeScript": map[string]interface{}{
									"url":    "https://scripts.example.invalid/up.sh?X-Amz-Signature=synthetic",
									"sha256": "def",
								},
							},
						},
					},
				},
			},
			want: map[string]interface{}{
				"components": []interface{}{
					map[string]interface{}{
						"type": "Drive",
						"firmware": []interface{}{
							map[string]interface{}{
								"artifacts": []interface{}{
									map[string]interface{}{
										"url":    "https://redacted@fw.example.invalid/et07.lod?" + auditObfuscatedValue,
										"sha256": "abc",
									},
									map[string]interface{}{"url": "https://fw.example.invalid/plain.bin"},
								},
								"upgradeScript": map[string]interface{}{
									"url":    "https://scripts.example.invalid/up.sh?" + auditObfuscatedValue,
									"sha256": "def",
								},
							},
						},
					},
				},
			},
		},
		{
			name: "hides a firmware URL that does not parse",
			body: map[string]interface{}{
				"upgradeScript": map[string]interface{}{"url": "https://fw.example.invalid/%zz?token=synthetic"},
			},
			want: map[string]interface{}{
				"upgradeScript": map[string]interface{}{"url": auditObfuscatedValue},
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			obfuscateRequestBody(tt.body)
			assert.Equal(t, tt.want, tt.body)
		})
	}
}

func TestPrepareAuditRequestBody(t *testing.T) {
	const malformedRequestBody = `{"password":"synthetic-secret"`

	tests := []struct {
		name    string
		reqBody string
		want    map[string]interface{}
		wantErr bool
	}{
		{
			name:    "preserves an object",
			reqBody: `{"name":"first"}`,
			want: map[string]interface{}{
				"name": "first",
			},
		},
		{
			name:    "wraps an array and obfuscates differently cased sensitive fields",
			reqBody: `[{"name":"first","DefaultBmcPassword":"synthetic-secret"}]`,
			want: map[string]interface{}{
				auditBodyValueField: []interface{}{
					map[string]interface{}{
						"name":               "first",
						"DefaultBmcPassword": auditObfuscatedValue,
					},
				},
			},
		},
		{
			name:    "wraps a string",
			reqBody: `"first"`,
			want: map[string]interface{}{
				auditBodyValueField: "first",
			},
		},
		{
			name:    "wraps a number",
			reqBody: `42`,
			want: map[string]interface{}{
				auditBodyValueField: float64(42),
			},
		},
		{
			name:    "wraps a boolean",
			reqBody: `true`,
			want: map[string]interface{}{
				auditBodyValueField: true,
			},
		},
		{
			name:    "wraps null",
			reqBody: `null`,
			want: map[string]interface{}{
				auditBodyValueField: nil,
			},
		},
		{
			name:    "records only safe metadata for malformed JSON",
			reqBody: malformedRequestBody,
			want: map[string]interface{}{
				auditBodyJSONParseFailedField: true,
			},
			wantErr: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := prepareAuditRequestBody([]byte(tt.reqBody))
			assert.Equal(t, tt.wantErr, err != nil)
			assert.Equal(t, tt.want, got)
		})
	}
}
