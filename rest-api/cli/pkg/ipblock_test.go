// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/openapi"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// testNewAppTenantIPBlocks checks the public command's request and lifecycle output.
func testNewAppTenantIPBlocks(t *testing.T) {
	const blockID = "8c1d1a06-90a2-4863-8ee1-6029265b9f0a"
	const block = `{"id":"` + blockID + `","name":"private","managed":false,"status":"Provisioning"}`
	for _, test := range []struct {
		name     string
		resource string
		args     []string
		method   string
		path     string
		query    string
		body     string
		status   int
		response string
	}{
		{
			name:   "create",
			args:   []string{"create", "--name", "private", "--site-id", "site-1", "--prefix", "10.0.0.0", "--prefix-length", "8", "--protocol-version", "IPv4", "--routing-type", "DatacenterOnly"},
			method: http.MethodPost, path: "/ipblock", status: http.StatusCreated, response: block,
			body: `{"name":"private","siteId":"site-1","prefix":"10.0.0.0","prefixLength":8,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
		},
		{
			name:   "list retained lifecycle state",
			args:   []string{"list", "--site-id", "site-1", "--status", "Provisioning"},
			method: http.MethodGet, path: "/ipblock", status: http.StatusOK, response: `[` + block + `]`,
			query: "siteId=site-1&status=Provisioning",
		},
		{
			name:   "get by ID without inventory lookup",
			args:   []string{"get", blockID},
			method: http.MethodGet, path: "/ipblock/" + blockID, status: http.StatusOK, response: block,
		},
		{
			name:   "clear description with an explicit empty flag",
			args:   []string{"update", "--description", "", blockID},
			method: http.MethodPatch, path: "/ipblock/" + blockID, status: http.StatusOK,
			body: `{"description":""}`, response: block,
		},
		{
			name:   "request deletion by ID without inventory lookup",
			args:   []string{"delete", blockID},
			method: http.MethodDelete, path: "/ipblock/" + blockID, status: http.StatusAccepted,
			response: `{"message":"Deletion request was accepted"}`,
		},
		{
			name: "unrelated VPC update still omits empty flags", resource: "vpc",
			args:   []string{"update", "--name", "renamed", "--network-security-group-id", "", "--power-resource-group", "", blockID},
			method: http.MethodPatch, path: "/vpc/" + blockID, status: http.StatusOK,
			body: `{"name":"renamed"}`, response: `{"id":"` + blockID + `","name":"renamed"}`,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, test.method, r.Method)
				assert.Equal(t, "/v2/org/test-org/nico"+test.path, r.URL.Path)
				assert.Equal(t, test.query, r.URL.RawQuery)
				body, err := io.ReadAll(r.Body)
				assert.NoError(t, err)
				if test.body == "" {
					assert.Empty(t, body)
				} else {
					assert.JSONEq(t, test.body, string(body))
				}
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(test.status)
				_, _ = io.WriteString(w, test.response)
			}))
			t.Cleanup(server.Close)
			app, err := NewApp(openapi.Spec)
			require.NoError(t, err)
			resource := test.resource
			if resource == "" {
				resource = "ip-block"
			}
			args := []string{"nicocli", "--base-url", server.URL, "--org", "test-org", "--token", "token", resource, test.args[0], "--output", "json"}
			args = append(args, test.args[1:]...)
			output := captureStdout(t, func() { err = app.Run(args) })
			require.NoError(t, err)
			assert.EqualValues(t, 1, calls.Load())
			assert.JSONEq(t, test.response, output)
		})
	}
}
