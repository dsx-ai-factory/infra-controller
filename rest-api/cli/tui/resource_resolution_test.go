// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestSession_fetchDPUMachines(t *testing.T) {
	for _, test := range []struct {
		name      string
		site      string
		wantError string
	}{
		{name: "all pages in selected site", site: "site-1"},
		{name: "missing site", wantError: "siteId must be resolved before DPU machines"},
	} {
		t.Run(test.name, func(t *testing.T) {
			requests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests++
				assert.Equal(t, "/v2/org/acme/nico/dpu", r.URL.Path)
				assert.Equal(t, test.site, r.URL.Query().Get("siteId"))
				assert.Equal(t, "100", r.URL.Query().Get("pageSize"))
				assert.Equal(t, strconv.Itoa(requests), r.URL.Query().Get("pageNumber"))
				if requests == 1 {
					machines := make([]map[string]string, 100)
					for i := range machines {
						machines[i] = map[string]string{"id": fmt.Sprintf("dpu-%d", i), "state": "Ready"}
					}
					assert.NoError(t, json.NewEncoder(w).Encode(machines))
					return
				}
				_, _ = io.WriteString(w, `[{"id":"last-dpu","labels":{"hostname":"bluefield"},"state":"Ready"}]`)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.site
			items, err := session.fetchDPUMachines(context.Background())
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				assert.Zero(t, requests)
				return
			}
			require.NoError(t, err)
			require.Len(t, items, 101)
			assert.Equal(t, "last-dpu", items[100].ID)
			assert.Equal(t, "bluefield", items[100].Name)
			assert.Equal(t, "Ready", items[100].Status)
			assert.Equal(t, 2, requests)
		})
	}
}

func TestSession_GeneratedResourceItems(t *testing.T) {
	t.Run("rack picker leaves legacy inventory in the session cache", func(t *testing.T) {
		session := NewSession(nil, "acme", "")
		legacy := NamedItem{Name: "Legacy"}
		managed := NamedItem{ID: "rack-b", Name: "Lab"}
		session.Cache.Set("rack", []NamedItem{legacy, managed})

		items, _, err := session.GeneratedResourceItems(context.Background(), GeneratedResourceDescriptor{ResourceType: "rack"}, nil)
		require.NoError(t, err)
		assert.Equal(t, []NamedItem{managed}, items)
		assert.Equal(t, []NamedItem{legacy, managed}, session.Cache.Get("rack"))
	})

	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	for _, test := range []struct {
		name           string
		command        string
		parameter      string
		resolvedValues map[string]string
		wantPath       string
		wantSiteID     string
		wantError      string
	}{
		{
			// The body's siteId is resolved before the DPU, without a selected scope.
			name:           "DPU Machine lookup uses the resolved Site",
			command:        "dpu-machine power",
			parameter:      "dpuMachineId",
			resolvedValues: map[string]string{"siteId": siteID},
			wantPath:       "/v2/org/acme/nico/dpu",
			wantSiteID:     siteID,
		},
		{
			name:      "DPU Machine lookup without a resolved Site or scope",
			command:   "dpu-machine power",
			parameter: "dpuMachineId",
			wantError: "siteId must be resolved before DPU machines",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var requests []string
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests = append(requests, r.URL.Path)
				assert.Equal(t, test.wantSiteID, r.URL.Query().Get("siteId"))
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, `[{"id":"dpu-1"}]`)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")

			descriptor := GeneratedPathResourceDescriptor(test.command, test.parameter)
			items, handled, err := session.GeneratedResourceItems(context.Background(), descriptor, test.resolvedValues)
			assert.True(t, handled)
			if test.wantError != "" {
				require.EqualError(t, err, test.wantError)
				assert.Empty(t, requests)
				return
			}
			require.NoError(t, err)
			require.Len(t, items, 1)
			assert.Equal(t, "dpu-1", items[0].ID)
			assert.Equal(t, []string{test.wantPath}, requests)
		})
	}
}

func TestSession_fetchNVLinkDomains(t *testing.T) {
	for _, test := range []struct {
		name      string
		site      string
		wantError string
	}{
		{name: "selected site", site: "site-1"},
		{name: "missing site", wantError: "siteId must be resolved before NVLink domains"},
	} {
		t.Run(test.name, func(t *testing.T) {
			requests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests++
				assert.Equal(t, "/v2/org/acme/nico/domain/nvlink", r.URL.Path)
				assert.Equal(t, test.site, r.URL.Query().Get("siteId"))
				_, _ = io.WriteString(w, `[{"id":"domain-1","name":"Domain One"},{"id":"domain-2","name":""}]`)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.site

			items, err := session.Resolver.Fetch(context.Background(), "domain")

			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				assert.Zero(t, requests)
				return
			}
			require.NoError(t, err)
			require.Len(t, items, 2)
			assert.Equal(t, "Domain One", items[0].Name)
			assert.Equal(t, "domain-1", items[0].ID)
			assert.Equal(t, "domain-2", items[1].Name)
			assert.Equal(t, 1, requests)
		})
	}
}

func TestSession_fetchSpectrumXPartitions(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v2/org/acme/nico/tenant/current":
			_, _ = io.WriteString(w, `{"id":"tenant-1"}`)
		case "/v2/org/acme/nico/spectrumx-partition":
			assert.Equal(t, "tenant-1", r.URL.Query().Get("tenantId"))
			assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
			_, _ = io.WriteString(w, `[
				{"id":"provider-partition","tenantId":null},
				{"id":"other-partition","tenantId":"tenant-2"},
				{"id":"partition-1","tenantId":"tenant-1","name":"training","status":"Ready"}
			]`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()
	session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
	session.Scope.SiteID = "site-1"
	session.Cache.Set("_infra_provider", []NamedItem{{Name: "acme", ID: "provider-1"}})
	items, err := session.fetchSpectrumXPartitions(context.Background())
	require.NoError(t, err)
	require.Len(t, items, 1)
	assert.Equal(t, "partition-1", items[0].ID)
	assert.Equal(t, "training", items[0].Name)
	assert.Equal(t, "Ready", items[0].Status)
}

func TestSession_fetchLabelKeys(t *testing.T) {
	for _, test := range []struct {
		name      string
		resource  string
		response  string
		wantCount int
		wantError string
	}{
		{name: "machine pages", resource: "machine", response: `["last/key"]`, wantCount: 101},
		{name: "empty result", resource: "machine", response: `[]`},
		{name: "invalid response", resource: "machine", response: `{}`, wantError: "parsing machine label keys"},
	} {
		t.Run(test.name, func(t *testing.T) {
			requests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests++
				assert.Equal(t, "/v2/org/acme/nico/"+test.resource+"/label/key", r.URL.Path)
				assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
				assert.Equal(t, "100", r.URL.Query().Get("pageSize"))
				assert.Equal(t, strconv.Itoa(requests), r.URL.Query().Get("pageNumber"))
				if requests == 1 && test.wantCount > 100 {
					keys := make([]string, 100)
					for i := range keys {
						keys[i] = fmt.Sprintf("key-%d", i)
					}
					assert.NoError(t, json.NewEncoder(w).Encode(keys))
					return
				}
				_, _ = io.WriteString(w, test.response)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "site-1"
			items, err := session.fetchLabelKeys(context.Background(), test.resource)
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				return
			}
			require.NoError(t, err)
			require.NotNil(t, items, "nil would make the resolver cache treat an empty result as a miss")
			require.Len(t, items, test.wantCount)
			if test.wantCount > 0 {
				assert.Equal(t, NamedItem{Name: "last/key", ID: "last/key"}, items[test.wantCount-1])
			}
			assert.Equal(t, test.wantCount/100+1, requests)
		})
	}
}

// TestSession_fetchBindableNetworkSegments checks the selector lists HostInband
// segments of the VPC's own Site, and of the Site in scope only when the VPC
// cannot be read.
func TestSession_fetchBindableNetworkSegments(t *testing.T) {
	for _, test := range []struct {
		name      string
		vpcStatus int
		vpc       string
		scopeSite string
		wantSite  string
		wantError string
	}{
		{name: "segments on the VPC Site", vpc: `{"siteId":"vpc-site"}`, scopeSite: "different-active-site", wantSite: "vpc-site"},
		{name: "VPC without site", vpc: `{}`, scopeSite: "different-active-site", wantError: "VPC vpc-1 has no siteId"},
		{name: "forbidden VPC uses the Site in scope", vpcStatus: http.StatusForbidden, scopeSite: "scope-site", wantSite: "scope-site"},
		{name: "forbidden VPC without a Site in scope", vpcStatus: http.StatusForbidden, wantError: "select a Site first"},
		{name: "missing VPC does not fall back", vpcStatus: http.StatusNotFound, scopeSite: "scope-site", wantError: "404"},
	} {
		t.Run(test.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/v2/org/acme/nico/vpc/vpc-1":
					if test.vpcStatus != 0 {
						w.WriteHeader(test.vpcStatus)
						_, _ = io.WriteString(w, `{"message":"denied"}`)
						return
					}
					_, _ = io.WriteString(w, test.vpc)
				case "/v2/org/acme/nico/network-segment":
					assert.Equal(t, test.wantSite, r.URL.Query().Get("siteId"))
					assert.Equal(t, "HostInband", r.URL.Query().Get("type"))
					_, _ = io.WriteString(w, `[{"id":"segment-1","name":"host-inband","status":"Ready"},{"id":"segment-2","name":""}]`)
				default:
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scopeSite

			descriptor := GeneratedPathResourceDescriptor("network-segment bind", "networkSegmentId")
			items, supported, err := session.GeneratedResourceItems(context.Background(), descriptor, map[string]string{"vpcId": "vpc-1"})
			assert.True(t, supported)
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				return
			}
			require.NoError(t, err)
			require.Len(t, items, 2)
			assert.Equal(t, "host-inband", items[0].Name)
			assert.Equal(t, "segment-1", items[0].ID)
			assert.Equal(t, "segment-2", items[1].Name)
		})
	}
}

func TestSession_fetchMachineChassis(t *testing.T) {
	for _, test := range []struct {
		name                 string
		machine              string
		endpointError        string
		wantError            string
		wantEndpointRequests int
	}{
		{name: "selected machine report", machine: `{"siteId":"machine-site"}`, wantEndpointRequests: 2},
		{
			name:                 "REST without machineId uses unfiltered pages",
			machine:              `{"siteId":"machine-site"}`,
			endpointError:        "Unknown query parameter specified in request: machineId",
			wantEndpointRequests: 3,
		},
		{
			name:                 "other bad request is returned",
			machine:              `{"siteId":"machine-site"}`,
			endpointError:        "Site is not in Registered state",
			wantError:            "API error 400: Site is not in Registered state",
			wantEndpointRequests: 1,
		},
		{name: "machine without site", machine: `{}`, wantError: "machine machine-1 has no siteId"},
	} {
		t.Run(test.name, func(t *testing.T) {
			pages := 0
			endpointRequests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/v2/org/acme/nico/machine/machine-1":
					_, _ = io.WriteString(w, test.machine)
				case "/v2/org/acme/nico/site-explorer/endpoint":
					endpointRequests++
					assert.Equal(t, "machine-site", r.URL.Query().Get("siteId"))
					if test.endpointError != "" && endpointRequests > 1 {
						assert.False(t, r.URL.Query().Has("machineId"))
					} else {
						assert.Equal(t, "machine-1", r.URL.Query().Get("machineId"))
					}
					if test.endpointError != "" && endpointRequests == 1 {
						w.WriteHeader(http.StatusBadRequest)
						assert.NoError(t, json.NewEncoder(w).Encode(map[string]string{"message": test.endpointError}))
						return
					}
					pages++
					assert.Equal(t, strconv.Itoa(pages), r.URL.Query().Get("pageNumber"))
					if pages == 1 {
						endpoints := make([]map[string]interface{}, 100)
						for i := range endpoints {
							endpoints[i] = map[string]interface{}{"report": map[string]interface{}{"machineId": "other-machine", "chassis": []map[string]string{{"id": "OtherChassis"}}}}
						}
						assert.NoError(t, json.NewEncoder(w).Encode(endpoints))
						return
					}
					_, _ = io.WriteString(w, `[{"report":{"machineId":"machine-1","chassis":[{"id":"Chassis_0"},{"id":"Chassis_1"}]}}]`)
				default:
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "different-active-site"
			items, err := session.fetchMachineChassis(context.Background(), "machine-1")
			assert.Equal(t, test.wantEndpointRequests, endpointRequests)
			assert.Equal(t, "different-active-site", session.Scope.SiteID)
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				assert.Zero(t, pages)
				return
			}
			require.NoError(t, err)
			require.Len(t, items, 2)
			assert.Equal(t, "Chassis_0", items[0].ID)
			assert.Equal(t, "Chassis_1", items[1].ID)
			assert.Equal(t, 2, pages)
		})
	}
}

func testRunGeneratedTUICommand_ResourceSelectors(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		name            string
		command         string
		method          string
		path            string
		args            []string
		scopeSiteID     string
		wantSiteIDQuery string
		responses       map[string]string
	}{
		{
			name: "DPU", command: "dpu-machine get", method: http.MethodGet,
			path:        "/v2/org/acme/nico/dpu/dpu-1",
			scopeSiteID: "site-1", wantSiteIDQuery: "site-1",
			responses: map[string]string{"/v2/org/acme/nico/dpu": `[{"id":"dpu-1"}]`},
		},
		{
			name: "explicit DPU ID", command: "dpu-machine get", method: http.MethodGet,
			path:        "/v2/org/acme/nico/dpu/dpu-1",
			args:        []string{"--site-id", "site-1", "dpu-1"},
			scopeSiteID: "old-site", wantSiteIDQuery: "site-1",
			responses: map[string]string{"/v2/org/acme/nico/dpu": `[{"id":"dpu-1"}]`},
		},
		{
			name: "SpectrumX", command: "spectrumx-partition get", method: http.MethodGet,
			path:        "/v2/org/acme/nico/spectrumx-partition/partition-1",
			scopeSiteID: "site-1",
			responses: map[string]string{
				"/v2/org/acme/nico/tenant/current":      `{"id":"tenant-1"}`,
				"/v2/org/acme/nico/spectrumx-partition": `[{"id":"partition-1","name":"training","tenantId":"tenant-1"}]`,
			},
		},
		{
			name: "explicit SpectrumX ID", command: "spectrumx-partition get", method: http.MethodGet,
			path:        "/v2/org/acme/nico/spectrumx-partition/partition-1",
			args:        []string{"partition-1"},
			scopeSiteID: "site-1",
			responses: map[string]string{
				"/v2/org/acme/nico/tenant/current":      `{"id":"tenant-1"}`,
				"/v2/org/acme/nico/spectrumx-partition": `[{"id":"partition-1","name":"training","tenantId":"tenant-1"}]`,
			},
		},
		{
			name: "chassis reset", command: "machine reset-machine-chassis reset-machine-chassis", method: http.MethodPatch,
			path:        "/v2/org/acme/nico/machine/machine-1/chassis/Chassis_0/reset",
			scopeSiteID: "site-1",
			responses: map[string]string{
				"/v2/org/acme/nico/machine/machine-1":      `{"siteId":"site-1"}`,
				"/v2/org/acme/nico/site-explorer/endpoint": `[{"report":{"machineId":"machine-1","chassis":[{"id":"Chassis_0"}]}}]`,
			},
		},
		{
			// No `/vpc` response: listing VPCs is forbidden for a Provider Admin.
			name: "network segment bind takes the VPC ID as entered", command: "network-segment bind", method: http.MethodPut,
			path:        "/v2/org/acme/nico/vpc/vpc-1/network-segment/segment-1",
			args:        []string{"vpc-1", "host-inband"},
			scopeSiteID: "site-1",
			responses: map[string]string{
				"/v2/org/acme/nico/vpc/vpc-1":       `{"siteId":"site-1"}`,
				"/v2/org/acme/nico/network-segment": `[{"id":"segment-1","name":"host-inband"}]`,
			},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			executed := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if test.wantSiteIDQuery != "" {
					assert.Equal(t, test.wantSiteIDQuery, r.URL.Query().Get("siteId"))
				}
				if r.URL.Path == test.path {
					executed++
					assert.Equal(t, test.method, r.Method)
					_, _ = io.WriteString(w, `{}`)
					return
				}
				response, ok := test.responses[r.URL.Path]
				assert.True(t, ok, "unexpected request: %s", r.URL)
				_, _ = io.WriteString(w, response)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scopeSiteID
			session.Cache.Set("machine", []NamedItem{{Name: "host", ID: "machine-1"}})
			_, err := withStdin(t, "y\n", func() (string, error) {
				var runErr error
				output := captureStdout(func() {
					runErr = requireTUICommand(t, test.command).Run(session, test.args)
				})
				return output, runErr
			})
			require.NoError(t, err)
			assert.Equal(t, 1, executed)
		})
	}
}

func testRunGeneratedTUICommand_DomainBodyScope(t *testing.T) {
	t.Helper()
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	const body = `{"siteId":"550e8400-e29b-41d4-a716-446655440000","state":"On"}`
	for _, test := range []struct {
		name      string
		args      []string
		scope     string
		fileBody  string
		stdin     string
		sites     []NamedItem
		wantError string
		// wantRequests lists requests made before a wantError stops the run.
		wantRequests []string
		declined     bool
	}{
		{
			name: "JSON supplies site without selected scope",
			args: []string{"--data", body, "Domain-A"},
		},
		{
			name:  "inline JSON overrides selected scope",
			args:  []string{"--data=" + body, "Domain-A"},
			scope: "old-site",
		},
		{
			name:     "file supplies site before domain lookup",
			scope:    "old-site",
			fileBody: body,
		},
		{
			name: "scalar flags still supply site",
			args: []string{"--site-id", siteID, "--state", "On", "Domain-A"},
		},
		{
			name:  "selected scope remains the fallback",
			args:  []string{"--state", "On", "Domain-A"},
			scope: siteID,
		},
		{
			name:  "missing scope prompts for site before domain lookup",
			args:  []string{"--state", "On", "Domain-A"},
			sites: []NamedItem{{ID: siteID}},
		},
		{
			// The body consumes the rest of stdin, so confirmation is read
			// first, as when --data-file - is passed through to the request.
			name:  "stdin body supplies site after confirmation",
			args:  []string{"--data-file", "-", "Domain-A"},
			stdin: "y\n" + body,
		},
		{
			name:     "declining before stdin body skips the request",
			args:     []string{"--data-file", "-", "Domain-A"},
			stdin:    "n\n" + body,
			declined: true,
		},
		{
			name:      "invalid body site prevents lookup",
			args:      []string{"--data", `{"siteId":17,"state":"On"}`, "Domain-A"},
			scope:     "old-site",
			wantError: "reading request site",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var requests []string
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests = append(requests, r.Method+" "+r.URL.Path)
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/domain/nvlink":
					assert.Equal(t, http.MethodGet, r.Method)
					assert.Equal(t, siteID, r.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `[{"id":"domain-1","name":"Domain-A"}]`)
				case "/v2/org/acme/nico/domain/nvlink/domain-1/power":
					assert.Equal(t, http.MethodPatch, r.Method)
					gotBody, err := io.ReadAll(r.Body)
					assert.NoError(t, err)
					assert.JSONEq(t, body, string(gotBody))
					_, _ = io.WriteString(w, `{}`)
				default:
					t.Errorf("unexpected request: %s", r.URL)
					w.WriteHeader(http.StatusNotFound)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scope
			sites := test.sites
			if sites == nil {
				sites = []NamedItem{{ID: siteID}, {ID: "old-site"}}
			}
			session.Cache.Set("site", sites)
			args := test.args
			if test.fileBody != "" {
				path := filepath.Join(t.TempDir(), "request.json")
				require.NoError(t, os.WriteFile(path, []byte(test.fileBody), 0600))
				args = []string{"--data-file", path, "Domain-A"}
			}
			input := "y\n"
			if test.stdin != "" {
				input = test.stdin
			}
			_, err := runSpecializedCommandWithInput(t, input, func() error {
				return requireTUICommand(t, "domain power-control power-control-nvlink-domain").Run(session, args)
			})
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				assert.Equal(t, test.wantRequests, requests)
				return
			}
			require.NoError(t, err)
			if test.declined {
				assert.Empty(t, requests)
				return
			}
			assert.Equal(t, []string{
				"GET /v2/org/acme/nico/domain/nvlink",
				"PATCH /v2/org/acme/nico/domain/nvlink/domain-1/power",
			}, requests)
		})
	}
}

func testRunGeneratedTUICommand_DPUMachineBodyScope(t *testing.T) {
	t.Helper()
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	const body = `{"siteId":"550e8400-e29b-41d4-a716-446655440000","action":"ForceRestart"}`
	for _, test := range []struct {
		name  string
		args  []string
		scope string
		sites []NamedItem
	}{
		{
			name:  "missing scope prompts for site before DPU lookup",
			args:  []string{"--action", "ForceRestart", "dpu-1"},
			sites: []NamedItem{{ID: siteID}},
		},
		{
			name:  "JSON site overrides selected scope for DPU lookup",
			args:  []string{"--data", body, "dpu-1"},
			scope: "old-site",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var requests []string
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests = append(requests, r.Method+" "+r.URL.Path)
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/dpu":
					assert.Equal(t, http.MethodGet, r.Method)
					assert.Equal(t, siteID, r.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `[{"id":"dpu-1"}]`)
				case "/v2/org/acme/nico/dpu/dpu-1/power":
					assert.Equal(t, http.MethodPatch, r.Method)
					gotBody, err := io.ReadAll(r.Body)
					assert.NoError(t, err)
					assert.JSONEq(t, body, string(gotBody))
					_, _ = io.WriteString(w, `{}`)
				default:
					t.Errorf("unexpected request: %s", r.URL)
					w.WriteHeader(http.StatusNotFound)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scope
			sites := test.sites
			if sites == nil {
				sites = []NamedItem{{ID: siteID}, {ID: "old-site"}}
			}
			session.Cache.Set("site", sites)
			_, err := runSpecializedCommandWithInput(t, "y\n", func() error {
				return requireTUICommand(t, "dpu-machine power").Run(session, test.args)
			})
			require.NoError(t, err)
			assert.Equal(t, []string{
				"GET /v2/org/acme/nico/dpu",
				"PATCH /v2/org/acme/nico/dpu/dpu-1/power",
			}, requests)
		})
	}
}

func testResolveGeneratedPathParameters_ExplicitDiscoveryValues(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		command string
		args    []string
	}{
		{command: "machine label-values list", args: []string{" Mixed/Case "}},
		{command: "expected-machine label-values list", args: []string{" Mixed/Case "}},
		{command: "machine reset-machine-chassis reset-machine-chassis", args: []string{"machine-1", "Chassis_0"}},
	} {
		t.Run(test.command, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				t.Errorf("explicit key or chassis ID should not need discovery: %s", r.URL)
				http.NotFound(w, r)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Cache.Set("machine", []NamedItem{{Name: "host", ID: "machine-1"}})
			got, _, err := resolveGeneratedPathParameters(session, requireGeneratedInfo(t, test.command), test.args, commandSuggestion{})
			require.NoError(t, err)
			assert.Equal(t, test.args, got)
		})
	}
}

// TestSession_ResolveGeneratedResource checks how an operator's selection
// maps to an inventory ID before the TUI sends a request.
func TestSession_ResolveGeneratedResource(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "routing profile", run: testResolveGeneratedResourceRoutingProfile},
		{name: "missing interactive resolver", run: testResolveGeneratedResourceMissingResolver},
		{name: "ambiguous names", run: testResolveGeneratedResourceAmbiguousNames},
		{name: "case matching", run: testResolveGeneratedResourceCaseMatching},
		{name: "firmware read continues after stalled rack inventory", run: testResolveGeneratedResourceRackLookupTimeout},
		{name: "caller cancels rack lookup", run: testResolveGeneratedResourceRackLookupCancelled},
	} {
		t.Run(tc.name, tc.run)
	}
}

// testResolveGeneratedResourceRackLookupTimeout checks that a delayed rack list
// leaves the firmware endpoint reachable by the exact ID the operator entered.
func testResolveGeneratedResourceRackLookupTimeout(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		client := appcli.NewClient("https://api.example.com", "acme", "token", nil, false)
		var paths []string
		client.HTTPClient.Transport = contextRoundTripFunc(func(req *http.Request) (*http.Response, error) {
			paths = append(paths, req.URL.EscapedPath())
			assert.Equal(t, http.MethodGet, req.Method)
			assert.Equal(t, "site-1", req.URL.Query().Get("siteId"))
			if req.URL.Path == "/v2/org/acme/nico/rack" {
				<-req.Context().Done()
				return nil, req.Context().Err()
			}
			return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(strings.NewReader(`{"components":[]}`))}, nil
		})
		session := NewSession(client, "acme", "")
		session.Scope.SiteID = "site-1"
		start := time.Now()

		cmd := requireTUICommand(t, "rack firmware-state get")
		err := cmd.Run(session, []string{" Lab Rack "})

		require.NoError(t, err)
		assert.Equal(t, autocompleteFetchTimeout, time.Since(start))
		assert.Equal(t, []string{"/v2/org/acme/nico/rack", "/v2/org/acme/nico/rack/%20Lab%20Rack%20/firmware"}, paths)
	})
}

// testResolveGeneratedResourceRackLookupCancelled checks that cancellation by
// the caller stops the lookup before the resolver can return a fallback ID.
func testResolveGeneratedResourceRackLookupCancelled(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	session := &Session{Resolver: NewResolver(NewCache())}
	session.Resolver.RegisterFetcher("rack", func(lookupCtx context.Context) ([]NamedItem, error) {
		cancel()
		return nil, lookupCtx.Err()
	})
	descriptor := GeneratedPathResourceDescriptor("rack firmware-state get", "id")

	item, supported, err := session.ResolveGeneratedResource(ctx, descriptor, nil, "Rack", "Lab Rack")

	require.ErrorIs(t, err, context.Canceled)
	assert.True(t, supported)
	assert.Nil(t, item)
}

func testResolveGeneratedResourceRoutingProfile(t *testing.T) {
	for _, test := range []struct {
		name      string
		scope     string
		args      []string
		wantSite  string
		profile   string
		wantError string
	}{
		{
			name:     "choose Site before discovering all profile pages",
			args:     []string{"Edge+%/tenant"},
			wantSite: "site-one",
		},
		{
			name:     "inherit Site scope",
			scope:    "site-two",
			args:     []string{"Edge+%/tenant"},
			wantSite: "site-two",
		},
		{
			name:     "explicit Site overrides scope",
			scope:    "site-one",
			args:     []string{"--site-id", "site-two", "Edge+%/tenant"},
			wantSite: "site-two",
		},
		{
			name:      "profile names remain case sensitive",
			scope:     "site-one",
			args:      []string{"edge+%/tenant"},
			wantSite:  "site-one",
			wantError: "no site-routing-profile-definition matching",
		},
		{
			name:     "profile whitespace distinguishes configured names",
			scope:    "site-one",
			args:     []string{" edge "},
			wantSite: "site-one",
			profile:  " edge ",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			profileName := test.profile
			if profileName == "" {
				profileName = "Edge+%/tenant"
			}
			var paths []string
			var pages []string
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				paths = append(paths, r.URL.Path)
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"site-one","name":"Site One","status":"Registered"}]`)
				case "/v2/org/acme/nico/site/routing-profile":
					assert.Equal(t, test.wantSite, r.URL.Query().Get("siteId"))
					assert.Equal(t, "100", r.URL.Query().Get("pageSize"))
					page := r.URL.Query().Get("pageNumber")
					pages = append(pages, page)
					w.Header().Set("X-Pagination", `{"total":101}`)
					if page == "1" {
						profiles := make([]map[string]string, 100)
						for i := range profiles {
							profiles[i] = map[string]string{"name": fmt.Sprintf("profile-%d", i)}
						}
						profiles[0] = map[string]string{"name": "edge"}
						require.NoError(t, json.NewEncoder(w).Encode(profiles))
					} else {
						require.NoError(t, json.NewEncoder(w).Encode([]map[string]string{{"name": profileName}}))
					}
				case "/v2/org/acme/nico/site/routing-profile/" + profileName:
					assert.Equal(t, test.wantSite, r.URL.Query().Get("siteId"))
					_, _ = fmt.Fprintf(w, `{"name":%q,"config":{}}`, profileName)
				default:
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scope
			var runErr error
			_ = captureStdout(func() {
				runErr = requireTUICommand(t, "site routing-profile-definition get").Run(session, test.args)
			})
			assert.Equal(t, []string{"1", "2"}, pages)
			if test.wantError != "" {
				require.ErrorContains(t, runErr, test.wantError)
				assert.NotContains(t, paths, "/v2/org/acme/nico/site/routing-profile/"+profileName)
				return
			}
			require.NoError(t, runErr)
			assert.Equal(t, "/v2/org/acme/nico/site/routing-profile/"+profileName, paths[len(paths)-1])
			assert.Equal(t, test.wantSite, session.Scope.SiteID)
		})
	}
}
