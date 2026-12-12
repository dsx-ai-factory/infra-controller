// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package server

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/signal"
	"slices"
	"sync"
	"syscall"
	"testing"
	"testing/synctest"
	"time"

	"github.com/getkin/kin-openapi/openapi3"
	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/sirupsen/logrus"
	logtest "github.com/sirupsen/logrus/hooks/test"
	"github.com/stretchr/testify/require"
	urfave "github.com/urfave/cli/v2"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

// TestNewHTTPServer protects the time left for MCP to write a tool error after a REST timeout.
func TestNewHTTPServer(t *testing.T) {
	for _, tc := range []struct{ name string }{
		// Use actual constructors so changing either component's budget cannot hide behind a copied default.
		{name: "body and tool read leave response time"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			client := appcli.NewClient("https://api.example.com", "acme", "token", nil, false)

			server := newHTTPServer("", http.NotFoundHandler())

			require.Greater(t, toolReadTimeout, cutil.WorkflowContextTimeout)
			require.Less(t, toolReadTimeout, client.HTTPClient.Timeout)
			require.GreaterOrEqual(t, server.WriteTimeout, server.ReadTimeout+toolReadTimeout+5*time.Second)
		})
	}
}

// TestReadGET protects the complete tool budget and preserves the SDK context needed for its JSON result.
func TestReadGET(t *testing.T) {
	for _, tc := range []struct {
		name         string
		ownerTimeout time.Duration
	}{
		// The child expires while the SDK parent can still serialize a timeout result.
		{name: "tool budget leaves parent alive"},
		// An owner with less time must stop the same outbound request earlier.
		{name: "shorter owner deadline", ownerTimeout: 2 * time.Second},
	} {
		t.Run(tc.name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				parent := context.Background()
				if tc.ownerTimeout != 0 {
					var cancel context.CancelFunc
					parent, cancel = context.WithTimeout(parent, tc.ownerTimeout)
					defer cancel()
				}
				client := appcli.NewClient("https://api.example.com", "acme", "token", nil, false)
				client.HTTPClient.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
					<-request.Context().Done()
					return nil, request.Context().Err()
				})
				started := time.Now()

				result := readGET(parent, client, "/v2/org/{org}/nico/rack/{id}/power", map[string]string{"id": "rack-01"}, nil)

				require.True(t, result.IsError)
				require.Len(t, result.Content, 1)
				text, ok := result.Content[0].(*mcp.TextContent)
				require.True(t, ok)
				require.Contains(t, text.Text, context.DeadlineExceeded.Error())
				// The retained HTTP transport error test owns SDK envelope/JSONResponse wiring.
				encoded, err := json.Marshal(result)
				require.NoError(t, err)
				var wire rpcToolCallResult
				require.NoError(t, json.Unmarshal(encoded, &wire))
				require.True(t, wire.IsError)
				require.Contains(t, firstText(wire), context.DeadlineExceeded.Error())
				if tc.ownerTimeout == 0 {
					require.NoError(t, parent.Err())
					require.Equal(t, toolReadTimeout, time.Since(started))
				} else {
					require.ErrorIs(t, parent.Err(), context.DeadlineExceeded)
					require.Equal(t, tc.ownerTimeout, time.Since(started))
				}
			})
		})
	}
}

func TestToolName(t *testing.T) {
	cases := []struct {
		operationID string
		want        string
	}{
		{"get-metadata", "nico_get_metadata"},
		{"get-all-site", "nico_get_all_site"},
		{"get-site-status-history", "nico_get_site_status_history"},
		{"get-current-tenant", "nico_get_current_tenant"},
		{"validate-rack", "nico_validate_rack"},
		{"validate-trays", "nico_validate_trays"},
		{"getFooStatus", "nico_get_foo_status"},
		{"GetAllSite", "nico_get_all_site"},
		{"get_already_snake", "nico_get_already_snake"},
	}
	for _, c := range cases {
		t.Run(c.operationID, func(t *testing.T) {
			require.Equal(t, c.want, toolName(c.operationID))
		})
	}
}

func TestToolDescription(t *testing.T) {
	t.Run("summary and description", func(t *testing.T) {
		op := &openapi3.Operation{
			OperationID: "get-foo",
			Summary:     "Retrieve Foo",
			Description: "More detail on Foo.",
		}
		require.Equal(t, "Retrieve Foo\n\nMore detail on Foo.", toolDescription(op))
	})
	t.Run("summary only", func(t *testing.T) {
		op := &openapi3.Operation{OperationID: "get-foo", Summary: "Retrieve Foo"}
		require.Equal(t, "Retrieve Foo", toolDescription(op))
	})
	t.Run("operationID fallback", func(t *testing.T) {
		op := &openapi3.Operation{OperationID: "get-foo"}
		require.Equal(t, "get-foo", toolDescription(op))
	})
}

func TestSameOrigin(t *testing.T) {
	tests := []struct {
		name string
		a    string
		b    string
		want bool
	}{
		{name: "same_origin", a: "https://example.com/a", b: "https://example.com/b", want: true},
		{name: "host_is_case_insensitive", a: "https://EXAMPLE.com/a", b: "https://example.com/b", want: true},
		{name: "implicit_and_explicit_default_port", a: "https://example.com/a", b: "https://example.com:443/b", want: true},
		{name: "different_scheme", a: "http://example.com/a", b: "https://example.com/b", want: false},
		{name: "different_host", a: "https://one.example.com/a", b: "https://two.example.com/b", want: false},
		{name: "different_effective_port", a: "https://example.com/a", b: "https://example.com:8443/b", want: false},
		{name: "equivalent_ipv6_literals", a: "http://[2001:0DB8:0:0:0:0:0:1]:19080/a", b: "http://[2001:db8::1]:19080/b", want: true},
		{name: "equivalent_ipv6_literals_with_zone", a: "http://[fe80:0:0:0:0:0:0:1%25eth0]/a", b: "http://[fe80::1%25eth0]/b", want: true},
		{name: "different_ipv6_literals", a: "http://[2001:db8::1]/a", b: "http://[2001:db8::2]/b", want: false},
		{name: "equivalent_ipv6_literals_different_scheme", a: "http://[2001:db8::1]:19080/a", b: "https://[2001:db8::1]:19080/b", want: false},
		{name: "equivalent_ipv6_literals_different_port", a: "http://[2001:db8::1]:19080/a", b: "http://[2001:db8::1]:19081/b", want: false},
		{name: "ipv6_zone_is_case_sensitive", a: "http://[fe80::1%25eth0]/a", b: "http://[fe80::1%25ETH0]/b", want: false},
		{name: "ipv4_mapped_ipv6_is_distinct_from_ipv4", a: "http://[::ffff:192.0.2.1]/a", b: "http://192.0.2.1/b", want: false},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			a, err := url.Parse(tt.a)
			require.NoError(t, err)
			b, err := url.Parse(tt.b)
			require.NoError(t, err)
			require.Equal(t, tt.want, sameOrigin(a, b))
		})
	}
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(req *http.Request) (*http.Response, error) {
	return f(req)
}

func TestSameOriginRedirectPolicy(t *testing.T) {
	const literalSource = "http://[2001:0DB8:0:0:0:0:0:1]:19080/source"
	tests := []struct {
		name          string
		source        string
		destination   string
		authorization string
		wantError     bool
	}{
		{name: "equivalent_literal_preserves_bearer", source: literalSource, destination: "http://[2001:db8::1]:19080/destination", authorization: "Bearer caller-token"},
		{name: "equivalent_literal_without_bearer", source: literalSource, destination: "http://[2001:db8::1]:19080/destination"},
		{name: "different_literal_receives_no_request", source: literalSource, destination: "http://[2001:db8::2]:19080/destination", authorization: "Bearer caller-token", wantError: true},
		{name: "dns_case_preserves_bearer", source: "https://NICo.example.com/source", destination: "https://nico.example.com/destination", authorization: "Bearer caller-token"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var requestURLs, authorizations []string
			client := &http.Client{
				CheckRedirect: sameOriginRedirectPolicy,
				Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
					requestURLs = append(requestURLs, req.URL.String())
					authorizations = append(authorizations, req.Header.Get("Authorization"))
					if len(requestURLs) == 1 {
						return &http.Response{
							StatusCode: http.StatusTemporaryRedirect,
							Header:     http.Header{"Location": []string{tt.destination}},
							Body:       http.NoBody,
						}, nil
					}
					return &http.Response{StatusCode: http.StatusOK, Body: http.NoBody}, nil
				}),
			}
			req, err := http.NewRequest(http.MethodGet, tt.source, nil)
			require.NoError(t, err)
			if tt.authorization != "" {
				req.Header.Set("Authorization", tt.authorization)
			}
			resp, err := client.Do(req)
			if tt.wantError {
				require.ErrorContains(t, err, "refusing cross-origin redirect")
				require.Equal(t, []string{tt.source}, requestURLs)
				require.Equal(t, []string{tt.authorization}, authorizations)
				return
			}
			require.NoError(t, err)
			defer resp.Body.Close()
			require.Equal(t, http.StatusOK, resp.StatusCode)
			require.Equal(t, []string{tt.source, tt.destination}, requestURLs)
			require.Equal(t, []string{tt.authorization, tt.authorization}, authorizations)
		})
	}
}

func TestSplitArgs(t *testing.T) {
	params := []*openapi3.Parameter{
		{Name: "org", In: "path"},
		{Name: "siteId", In: "path"},
		{Name: "pageNumber", In: "query"},
		{Name: "pageSize", In: "query"},
	}
	in := map[string]any{
		"siteId":     "abc-123",
		"pageNumber": float64(5),
		"pageSize":   float64(50),
		"org":        "should-not-appear-here",
		"token":      "should-be-ignored-by-splitArgs",
		"base_url":   "should-be-ignored",
		"unknown":    "ignored",
	}
	pathParams, queryParams, err := splitArgs(in, params)
	require.NoError(t, err)
	require.Equal(t, map[string]string{"siteId": "abc-123"}, pathParams)
	require.Equal(t, map[string]string{"pageNumber": "5", "pageSize": "50"}, queryParams)
}

func TestSplitArgs_UnsupportedType(t *testing.T) {
	params := []*openapi3.Parameter{
		{Name: "tags", In: "query"},
	}
	in := map[string]any{
		"tags": []string{"a", "b"},
	}
	_, _, err := splitArgs(in, params)
	require.Error(t, err)
	require.Contains(t, err.Error(), "tags")
}

func TestCoerceToString(t *testing.T) {
	cases := []struct {
		name   string
		in     any
		want   string
		wantOK bool
	}{
		{"string", "foo", "foo", true},
		{"empty_string", "", "", true},
		{"int_as_float64", float64(42), "42", true},
		{"negative_int_as_float64", float64(-3), "-3", true},
		{"float_with_fraction", float64(3.14), "3.14", true},
		{"bool_true", true, "true", true},
		{"bool_false", false, "false", true},
		{"int", 7, "7", true},
		{"int64", int64(99), "99", true},
		{"json_number", json.Number("12345"), "12345", true},
		{"nil", nil, "", true},
		{"unsupported_slice", []int{1, 2}, "", false},
		{"unsupported_map", map[string]any{"a": 1}, "", false},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got, ok := coerceToString(c.in)
			require.Equal(t, c.wantOK, ok)
			require.Equal(t, c.want, got)
		})
	}
}

func TestSortedPaths(t *testing.T) {
	paths := map[string]*openapi3.PathItem{
		"/z": {}, "/a": {}, "/m": {},
	}
	require.Equal(t, []string{"/a", "/m", "/z"}, sortedPaths(paths))
}

func TestPaginationMeta(t *testing.T) {
	t.Run("absent header is nil", func(t *testing.T) {
		require.Nil(t, paginationMeta(http.Header{}))
		require.Nil(t, paginationMeta(nil))
	})
	t.Run("json header parsed into structured fields", func(t *testing.T) {
		h := http.Header{"X-Pagination": []string{`{"pageNumber":1,"pageSize":50,"total":1234,"orderBy":null}`}}
		m := paginationMeta(h)
		require.NotNil(t, m)
		p, ok := m["pagination"].(map[string]any)
		require.True(t, ok)
		require.Equal(t, float64(1234), p["total"])
		require.Equal(t, float64(1), p["pageNumber"])
	})
	t.Run("non-json header falls back to raw string", func(t *testing.T) {
		h := http.Header{"X-Pagination": []string{"weird-value"}}
		require.Equal(t, "weird-value", paginationMeta(h)["pagination"])
	})
}

func TestJSONResult_AttachesPagination(t *testing.T) {
	res := jsonResult([]byte(`[{"id":"a"}]`), http.Header{"X-Pagination": []string{`{"total":7}`}})
	require.Len(t, res.Content, 1)
	require.Equal(t, float64(7), res.Meta["pagination"].(map[string]any)["total"])

	// No pagination header -> no _meta attached.
	require.Nil(t, jsonResult([]byte(`[]`), http.Header{}).Meta)
}

// TestBuildServer_SyntheticSpec exercises BuildServer end-to-end on a
// hand-crafted YAML spec to assert tool registration does not panic and
// no error escapes for any combination of GET, POST, and parameterless
// path items. The downstream tool list is verified at the HTTP layer
// in transport_test.go.
func TestBuildServer_SyntheticSpec(t *testing.T) {
	specYAML := []byte(`
openapi: 3.0.0
info:
  title: Test
  version: 0.0.1
paths:
  /v2/org/{org}/nico/foo:
    parameters:
      - name: org
        in: path
        required: true
        schema: {type: string}
    get:
      operationId: get-all-foo
      summary: List foos
      parameters:
        - name: pageSize
          in: query
          schema: {type: integer}
  /v2/org/{org}/nico/foo/{fooId}:
    parameters:
      - name: org
        in: path
        required: true
        schema: {type: string}
      - name: fooId
        in: path
        required: true
        schema: {type: string}
    get:
      operationId: get-foo
      summary: Retrieve a foo
  /v2/org/{org}/nico/foo/{fooId}/status-history:
    parameters:
      - name: org
        in: path
        required: true
        schema: {type: string}
      - name: fooId
        in: path
        required: true
        schema: {type: string}
    get:
      operationId: get-foo-status-history
      summary: Foo status history
  /v2/org/{org}/nico/skip:
    parameters:
      - name: org
        in: path
        required: true
    post:
      operationId: create-skip
      summary: Excluded mutation
`)

	server, err := BuildServer(specYAML, Options{BaseURL: "http://example.test", Org: "demo"})
	require.NoError(t, err)
	require.NotNil(t, server)
}

func TestBuildServer_RejectsInvalidSpec(t *testing.T) {
	_, err := BuildServer([]byte("not: valid: yaml: ::"), Options{})
	require.Error(t, err)
}

func TestRegisterHandler_ValidPath(t *testing.T) {
	mux := http.NewServeMux()
	err := registerHandler(mux, "/mcp", http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	require.NoError(t, err)
}

func TestRegisterHandler_InvalidPatternReturnsError(t *testing.T) {
	mux := http.NewServeMux()
	err := registerHandler(mux, "/{", http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	require.Error(t, err)
	require.Contains(t, err.Error(), "invalid --path")
}

// TestRun protects the tracing the real binary starts: an endpoint variable
// turns export on before the MCP server is built, a bad tracing variable is
// logged and does not stop the server, and the spans still queued are flushed
// when it stops, after the listeners have drained and within the flush timeout.
func TestRun(t *testing.T) {
	// docs/operations/nico-mcp.md promises this value; the bounds below are counted from it.
	require.Equal(t, 5*time.Second, tracingShutdownTimeout)
	for _, tc := range []struct {
		name string
		// scheduleDelay is OTEL_BSP_SCHEDULE_DELAY, in milliseconds.
		scheduleDelay string
		// inFlight sends SIGTERM while the tool call is waiting for NICo REST.
		inFlight bool
		// collectorHangs makes the collector take the export and never answer.
		collectorHangs bool
		// wantExports is the number of OTLP requests the collector receives,
		// none of them before the server stops.
		wantExports int
		// wantErrorLogs are the error-level messages Run logs.
		wantErrorLogs []string
	}{
		{
			// The batch delay outlasts the test, so only the flush on shutdown can deliver the span.
			name:          "an endpoint variable exports the tool call span when the server stops",
			scheduleDelay: "10000",
			wantExports:   1,
		},
		{
			name:          "a bad tracing variable is logged and leaves the server running without tracing",
			scheduleDelay: "not-a-number",
			wantErrorLogs: []string{"nico-mcp: failed to initialize tracing: OTEL_BSP_SCHEDULE_DELAY must be an integer from 100 through 10000"},
		},
		{
			// The call's span ends while the listeners drain, so a flush before the drain would lose it.
			name:          "the span of a call in flight at SIGTERM is exported",
			scheduleDelay: "10000",
			inFlight:      true,
			wantExports:   1,
		},
		{
			// Only the flush timeout ends this wait; without it the exporter retries for 30 seconds.
			name:           "a collector that does not answer holds shutdown for the flush timeout only",
			scheduleDelay:  "10000",
			collectorHangs: true,
			wantExports:    1,
			wantErrorLogs:  []string{"nico-mcp: failed to shut down tracing: context deadline exceeded"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			resetTracing(t)
			// Run logs through the standard logrus logger.
			logs := &logtest.Hook{}
			previousHooks := logrus.StandardLogger().ReplaceHooks(logrus.LevelHooks{})
			logrus.StandardLogger().AddHook(logs)
			t.Cleanup(func() { logrus.StandardLogger().ReplaceHooks(previousHooks) })

			// release lets a held collector or NICo REST request finish.
			release := make(chan struct{})
			var releaseOnce sync.Once
			releaseHeld := func() { releaseOnce.Do(func() { close(release) }) }

			var mu sync.Mutex
			var exports [][]byte
			exported := func() [][]byte {
				mu.Lock()
				defer mu.Unlock()
				return slices.Clone(exports)
			}
			collector := httptest.NewServer(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
				body, _ := io.ReadAll(r.Body)
				mu.Lock()
				exports = append(exports, body)
				mu.Unlock()
				if tc.collectorHangs {
					<-release
				}
			}))
			defer collector.Close()
			arrived := make(chan struct{}, 1)
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				if tc.inFlight {
					arrived <- struct{}{}
					<-release
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = w.Write([]byte(`{}`))
			}))
			defer upstream.Close()
			// Deferred last so it runs first: the servers wait for held requests to finish.
			defer releaseHeld()

			// Blank these, so that of the variables named here only the two set
			// last configure tracing, whatever the tests inherit.
			for _, name := range []string{
				"OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "OTEL_EXPORTER_OTLP_PROTOCOL", "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
				"OTEL_EXPORTER_OTLP_COMPRESSION", "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", "OTEL_SERVICE_NAME",
				"OTEL_RESOURCE_ATTRIBUTES", "OTEL_TRACES_SAMPLER", "OTEL_PROPAGATORS",
				"OTEL_EXPORTER_OTLP_TIMEOUT", "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "OTEL_BSP_EXPORT_TIMEOUT",
				"OTEL_BSP_MAX_QUEUE_SIZE", "OTEL_BSP_MAX_EXPORT_BATCH_SIZE",
			} {
				t.Setenv(name, "")
			}
			t.Setenv("OTEL_EXPORTER_OTLP_ENDPOINT", collector.URL)
			t.Setenv("OTEL_BSP_SCHEDULE_DELAY", tc.scheduleDelay)

			listener, err := net.Listen("tcp", "127.0.0.1:0")
			require.NoError(t, err)
			address := listener.Addr().String()
			require.NoError(t, listener.Close())

			// The test takes SIGTERM as well, so one sent before Run listens for
			// it cannot end the test binary.
			signals := make(chan os.Signal, 1)
			signal.Notify(signals, syscall.SIGTERM)
			defer signal.Stop(signals)

			app := &urfave.App{
				Flags: ServeFlags(),
				Action: func(c *urfave.Context) error {
					return Run(c, []byte(synthSpec))
				},
			}
			done := make(chan error, 1)
			go func() {
				done <- app.Run([]string{"nico-mcp", "--listen", address, "--base-url", upstream.URL, "--org", "tester"})
			}()
			listening := func() bool {
				conn, dialErr := net.Dial("tcp", address)
				if dialErr != nil {
					return false
				}
				_ = conn.Close()
				return true
			}
			require.Eventually(t, listening, 10*time.Second, 10*time.Millisecond, "nico-mcp is not listening")

			// The call runs beside the test, so SIGTERM can arrive while it waits.
			type callResult struct {
				status int
				body   []byte
				err    error
			}
			called := make(chan callResult, 1)
			go func() {
				var result callResult
				defer func() { called <- result }()
				var req *http.Request
				req, result.err = http.NewRequest(http.MethodPost, "http://"+address+"/mcp", bytes.NewReader(jsonrpcRequest(1, "tools/call", map[string]any{
					"name":      "nico_get_all_foo",
					"arguments": map[string]any{},
				})))
				if result.err != nil {
					return
				}
				req.Header.Set("Content-Type", "application/json")
				req.Header.Set("Accept", "application/json, text/event-stream")
				var resp *http.Response
				resp, result.err = http.DefaultClient.Do(req)
				if result.err != nil {
					return
				}
				defer resp.Body.Close()
				result.status = resp.StatusCode
				result.body, result.err = io.ReadAll(resp.Body)
			}()
			requireCalled := func() {
				result := <-called
				require.NoError(t, result.err)
				require.Equal(t, http.StatusOK, result.status)
				toolResult := decodeToolCallResult(t, result.body)
				require.False(t, toolResult.IsError, "tool call failed: %s", result.body)
				// A JSON-RPC error has no result, so it decodes as one that did not fail.
				require.NotEmpty(t, firstText(toolResult), "tool call returned no result: %s", result.body)
			}
			if tc.inFlight {
				select {
				case <-arrived:
				case result := <-called:
					require.Failf(t, "the tool call ended without waiting for NICo REST", "status %d, error %v: %s", result.status, result.err, result.body)
				}
			} else {
				requireCalled()
			}
			require.Empty(t, exported(), "exports before the server stops")

			// The signal is sent again when Run was not yet listening for it.
			// The test sees each one arrive before going on, so none is still
			// on its way when the test stops taking them.
			process, err := os.FindProcess(os.Getpid())
			require.NoError(t, err)
			sigterm := func() {
				_ = process.Signal(syscall.SIGTERM)
				<-signals
			}
			if tc.inFlight {
				// A closed listener shows that Run is draining the call.
				require.Eventually(t, func() bool {
					sigterm()
					return !listening()
				}, 10*time.Second, 10*time.Millisecond, "the listener did not close after SIGTERM")
				require.Empty(t, exported(), "exports while the call is in flight")
				releaseHeld()
				requireCalled()
			}
			if tc.collectorHangs {
				// Uptime before the stop, so a flush timeout that began when
				// the server started would run out early.
				time.Sleep(250 * time.Millisecond)
			}
			stopping := time.Now()
			var runErr error
			require.Eventually(t, func() bool {
				sigterm()
				select {
				case runErr = <-done:
					return true
				case <-time.After(50 * time.Millisecond):
					return false
				}
			}, tracingShutdownTimeout+3*time.Second, time.Millisecond, "Run did not return within the flush timeout after SIGTERM")
			require.NoError(t, runErr)
			if tc.collectorHangs {
				// The flush gets its whole timeout, counted from the stop.
				require.GreaterOrEqual(t, time.Since(stopping), tracingShutdownTimeout, "the flush gave up before its timeout")
			}

			flushed := exported()
			require.Len(t, flushed, tc.wantExports)
			for _, export := range flushed {
				require.True(t, bytes.Contains(export, []byte("nico-mcp")), "the export does not name the nico-mcp service")
				require.True(t, bytes.Contains(export, []byte("tools/call nico_get_all_foo")), "the export does not hold the tool call span")
			}
			var errorLogs []string
			for _, entry := range logs.AllEntries() {
				if entry.Level == logrus.ErrorLevel {
					errorLogs = append(errorLogs, entry.Message)
				}
			}
			require.Equal(t, tc.wantErrorLogs, errorLogs)
		})
	}
}
