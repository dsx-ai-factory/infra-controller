// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestCmdIPBlockCreate checks role-specific prompts without duplicating REST's
// prefix policy. Role lookup failures must not silently select a different owner.
func TestCmdIPBlockCreate(t *testing.T) {
	for _, test := range []struct {
		name           string
		providerStatus int
		createStatus   int
		errorResponse  string
		input          string
		body           string
		wantError      string
		wantTenant     bool
	}{
		{
			name: "tenant admin including provider viewer", providerStatus: http.StatusForbidden, createStatus: http.StatusCreated,
			input: "private\n10.0.0.0\n8\n", wantTenant: true,
			body: `{"name":"private","siteId":"site-1","prefix":"10.0.0.0","prefixLength":8,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
		},
		{
			name: "provider admin takes precedence over tenant admin", providerStatus: http.StatusOK, createStatus: http.StatusCreated,
			input: "public\nIPv6\nPublic\n2001:db8::\n64\n",
			body:  `{"name":"public","siteId":"site-1","prefix":"2001:db8::","prefixLength":64,"protocolVersion":"IPv6","routingType":"Public"}`,
		},
		{
			name: "tenant fallback when the provider is not initialized", providerStatus: http.StatusNotFound, createStatus: http.StatusCreated,
			input: "private\n10.0.0.0\n8\n", wantTenant: true,
			body: `{"name":"private","siteId":"site-1","prefix":"10.0.0.0","prefixLength":8,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
		},
		{
			name: "provider lookup failure keeps all choices", providerStatus: http.StatusInternalServerError, createStatus: http.StatusCreated,
			input: "public\nIPv6\nPublic\n2001:db8::\n64\n",
			body:  `{"name":"public","siteId":"site-1","prefix":"2001:db8::","prefixLength":64,"protocolVersion":"IPv6","routingType":"Public"}`,
		},
		{
			name: "REST rejects a caller without tenant write access", providerStatus: http.StatusForbidden, createStatus: http.StatusForbidden,
			input: "private\n10.0.0.0\n8\n", wantTenant: true,
			body:          `{"name":"private","siteId":"site-1","prefix":"10.0.0.0","prefixLength":8,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
			errorResponse: `{"message":"User does not have Provider or Tenant role with org"}`,
			wantError:     "User does not have Provider or Tenant role with org",
		},
		{
			name: "REST admission error remains visible", providerStatus: http.StatusForbidden, createStatus: http.StatusBadRequest,
			input: "private\n192.0.2.0\n24\n", wantTenant: true,
			body:          `{"name":"private","siteId":"site-1","prefix":"192.0.2.0","prefixLength":24,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
			errorResponse: `{"message":"Error validating IP Block creation request data","data":{"prefix":"prefix must be within RFC1918 address space"}}`,
			wantError:     "prefix must be within RFC1918 address space",
		},
		{
			name: "missing Provider diagnostic comes from admission", providerStatus: http.StatusNotFound, createStatus: http.StatusBadRequest,
			input: "private\n10.0.0.0\n8\n", wantTenant: true,
			body:          `{"name":"private","siteId":"site-1","prefix":"10.0.0.0","prefixLength":8,"protocolVersion":"IPv4","routingType":"DatacenterOnly"}`,
			errorResponse: `{"message":"User has Provider role but org doesn't have an Infrastructure Provider associated"}`,
			wantError:     "org doesn't have an Infrastructure Provider associated",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var creates atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/infrastructure-provider/current/stats":
					assert.Equal(t, http.MethodGet, r.Method)
					w.WriteHeader(test.providerStatus)
					_, _ = io.WriteString(w, `{}`)
				case "/v2/org/acme/nico/ipblock":
					assert.Equal(t, http.MethodPost, r.Method)
					creates.Add(1)
					body, err := io.ReadAll(r.Body)
					assert.NoError(t, err)
					assert.JSONEq(t, test.body, string(body))
					w.WriteHeader(test.createStatus)
					if test.errorResponse != "" {
						_, _ = io.WriteString(w, test.errorResponse)
						return
					}
					_, _ = io.WriteString(w, `{"id":"block-1","name":"private","status":"Provisioning"}`)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL.Path)
					http.NotFound(w, r)
				}
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Cache.Set("site", []NamedItem{{ID: "site-1", Name: "site-one"}})
			session.Cache.Set("ip-block", []NamedItem{{ID: "stale"}})
			output, err := runSpecializedCommandWithInput(t, test.input, func() error {
				return specializedRegressionCommand(t, "ip-block create").Run(session, nil)
			})
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				assert.NotNil(t, session.Cache.Get("ip-block"))
			} else {
				require.NoError(t, err)
				assert.Contains(t, output, "IP block created:")
				assert.Nil(t, session.Cache.Get("ip-block"))
			}
			if test.body == "" {
				assert.Zero(t, creates.Load())
			} else {
				assert.EqualValues(t, 1, creates.Load())
			}
			if !test.wantTenant {
				assert.Contains(t, output, "Protocol version")
				assert.Contains(t, output, "Routing type")
				assert.NotContains(t, output, "RFC1918")
			}
			if test.providerStatus == http.StatusInternalServerError {
				assert.Contains(t, output, "Could not check provider access")
				assert.Contains(t, output, "API error 500")
				assert.Contains(t, output, "Showing all IP Block options; the API will validate the request.")
			}
			if test.wantTenant {
				assert.Contains(t, output, "DatacenterOnly")
				assert.Contains(t, output, "RFC1918 IPv4 prefix")
				assert.Contains(t, output, "Prefix length (8-31)")
				assert.NotContains(t, output, "Protocol version")
				assert.NotContains(t, output, "Routing type")
			}
			if test.name == "REST admission error remains visible" {
				assert.ErrorContains(t, err, "Error validating IP Block creation request data")
			}
		})
	}
}

// TestCmdIPBlockDelete separates request acceptance from inventory removal.
func TestCmdIPBlockDelete(t *testing.T) {
	var deletes, lists atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/v2/org/acme/nico/infrastructure-provider/current":
			w.WriteHeader(http.StatusForbidden)
		case "/v2/org/acme/nico/ipblock/block-1":
			assert.Equal(t, http.MethodDelete, r.Method)
			deletes.Add(1)
			w.WriteHeader(http.StatusAccepted)
			_, _ = io.WriteString(w, `{"message":"Deletion request was accepted"}`)
		case "/v2/org/acme/nico/ipblock":
			assert.Equal(t, http.MethodGet, r.Method)
			assert.Equal(t, "tenant-1", r.URL.Query().Get("tenantId"))
			if lists.Add(1) == 1 {
				_, _ = io.WriteString(w, `[{"id":"block-1","name":"private","status":"Deleting","siteId":"site-1","tenantId":"tenant-1","managed":false}]`)
			} else {
				_, _ = io.WriteString(w, `[]`)
			}
		default:
			t.Errorf("unexpected request: %s %s", r.Method, r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(server.Close)
	session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
	session.Cache.Set("_tenant", []NamedItem{{Name: "acme", ID: "tenant-1"}})
	session.Cache.Set("ip-block", []NamedItem{{Name: "private", ID: "block-1", Status: "Ready"}})

	output, err := runSpecializedCommandWithInput(t, "y\n", func() error {
		return specializedRegressionCommand(t, "ip-block delete").Run(session, []string{"block-1"})
	})
	require.NoError(t, err)
	assert.EqualValues(t, 1, deletes.Load())
	assert.Contains(t, output, "IP block deletion requested: private")
	assert.Contains(t, output, "Use ip-block list to check its status.")
	assert.NotContains(t, output, "IP block deleted")
	assert.Nil(t, session.Cache.Get("ip-block"))

	// A refreshed list retains Deleting, then drops the row after inventory removes it.
	for _, want := range []string{"NAME STATUS SITE ID private Deleting site-1 block-1", "NAME STATUS SITE ID"} {
		output, err = runSpecializedCommandWithInput(t, "", func() error {
			return specializedRegressionCommand(t, "ip-block list").Run(session, nil)
		})
		require.NoError(t, err)
		require.Contains(t, output, "NAME")
		table := output[strings.Index(output, "NAME"):]
		assert.Equal(t, want, strings.Join(strings.Fields(table), " "))
		session.Cache.fetched["ip-block"] = time.Now().Add(-session.Cache.ttl - time.Second)
	}
	assert.EqualValues(t, 2, lists.Load())
}

// TestCmdVPCPrefixDelete checks that the child's asynchronous deletion is not
// announced as complete before its retained inventory row disappears.
func TestCmdVPCPrefixDelete(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		assert.Equal(t, http.MethodDelete, r.Method)
		assert.Equal(t, "/v2/org/acme/nico/vpc-prefix/prefix-1", r.URL.Path)
		w.WriteHeader(http.StatusAccepted)
		_, _ = io.WriteString(w, `{"message":"Deletion request was accepted"}`)
	}))
	t.Cleanup(server.Close)
	session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
	session.Cache.Set("vpc-prefix", []NamedItem{{ID: "prefix-1", Name: "private-vpc", Status: "Ready"}})
	output, err := runSpecializedCommandWithInput(t, "y\n", func() error {
		return specializedRegressionCommand(t, "vpc-prefix delete").Run(session, []string{"prefix-1"})
	})
	require.NoError(t, err)
	assert.Contains(t, output, "VPC prefix deletion requested: private-vpc")
	assert.Contains(t, output, "Use vpc-prefix list to check its status.")
	assert.NotContains(t, output, "VPC prefix deleted")
	assert.Nil(t, session.Cache.Get("vpc-prefix"))
}
