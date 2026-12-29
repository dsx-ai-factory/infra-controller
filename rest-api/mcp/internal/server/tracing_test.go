// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package server

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"strconv"
	"sync"
	"testing"

	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/stretchr/testify/require"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/noop"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
)

// resetTracing leaves no tracer provider or propagator behind for later tests.
// It sets empty ones instead of restoring the previous values, because the
// default global ones keep delegating to the first provider and propagator a
// test installs.
func resetTracing(t *testing.T) {
	t.Helper()
	t.Cleanup(func() {
		otel.SetTracerProvider(noop.NewTracerProvider())
		otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator())
	})
}

// TestTraceToolCalls protects the span one tool call records and the trace
// context its NICo REST request carries, driven through the real MCP handler
// so the middleware wiring and the REST client are part of the proof.
func TestTraceToolCalls(t *testing.T) {
	const (
		tool           = "nico_get_all_foo"
		inboundTraceID = "0123456789abcdef0123456789abcdef"
		inboundSpanID  = "0123456789abcdef"
		metaTraceID    = "fedcba9876543210fedcba9876543210"
		metaSpanID     = "fedcba9876543210"
		metaParent     = "00-" + metaTraceID + "-" + metaSpanID + "-01"
	)
	// restContext is the trace context NICo REST receives.
	type restContext int
	const (
		noContext restContext = iota
		// spanContext is the recorded span's own context.
		spanContext
		// callerContext is the caller's context, unchanged.
		callerContext
	)
	for _, tc := range []struct {
		name string
		// exporting installs a recording tracer provider, as a configured OTLP
		// endpoint does. Otherwise spans are not recorded.
		exporting bool
		// propagators is OTEL_PROPAGATORS; empty keeps the W3C default.
		propagators string
		// callBaseURL starts the server with no base URL, so the call names
		// NICo REST in its base_url argument and brings a token of its own.
		callBaseURL bool
		// inbound sends the caller's trace context in the HTTP headers of the
		// MCP request.
		inbound bool
		// meta is params._meta of the tools/call message.
		meta map[string]any
		// wantMetaParent expects the span to continue the trace context in
		// meta and to take nothing from the HTTP headers.
		wantMetaParent bool
		// upstreamStatus is the NICo REST response; 0 means 200.
		upstreamStatus int
		// method is the MCP method sent; empty sends tools/call.
		method string
		// tool is the called tool name; empty calls nico_get_all_foo.
		tool      string
		arguments map[string]any
		// wantSpan expects exactly one recorded span; otherwise none.
		wantSpan bool
		// wantErrorType is the span's error.type; empty means the span did not fail.
		wantErrorType    string
		wantRESTRequests int
		wantRESTContext  restContext
		// wantTools is the number of tools a tools/list response names.
		wantTools int
	}{
		{
			// The token argument and the inbound bearer must not reach the span.
			name:             "success records one server span that is the parent of the REST request",
			exporting:        true,
			arguments:        map[string]any{"token": "argument-token", "pageSize": 7},
			wantSpan:         true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// The REST error text can repeat caller input, so only its class is recorded.
			name:             "REST error fails the span as a tool error",
			exporting:        true,
			upstreamStatus:   http.StatusNotFound,
			wantSpan:         true,
			wantErrorType:    "tool_error",
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// The SDK rejects this before the tool handler runs, inside an HTTP 200 response.
			name:          "arguments that fail the input schema fail the span with the JSON-RPC code and send no REST request",
			exporting:     true,
			arguments:     map[string]any{"pageSize": "test"},
			wantSpan:      true,
			wantErrorType: "-32602",
		},
		{
			// A caller-supplied name must never become a span name or attribute.
			name:      "unknown tool records no span",
			exporting: true,
			tool:      "nico_not_a_tool",
		},
		{
			// Every MCP request passes through the middleware, not only tool calls.
			name:      "a request that is not a tool call is answered and records no span",
			exporting: true,
			method:    "tools/list",
			wantTools: 3,
		},
		{
			name:             "inbound trace context becomes the span's parent",
			exporting:        true,
			inbound:          true,
			wantSpan:         true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			name:             "trace context in params._meta becomes the span's parent",
			exporting:        true,
			meta:             map[string]any{"traceparent": metaParent},
			wantSpan:         true,
			wantMetaParent:   true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// The tracestate and baggage in the headers belong to the trace
			// that lost, so they must not travel with the one in params._meta.
			name:             "params._meta wins over the HTTP headers and takes nothing from them",
			exporting:        true,
			inbound:          true,
			meta:             map[string]any{"traceparent": metaParent, "tracestate": "meta=state"},
			wantSpan:         true,
			wantMetaParent:   true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// A caller that did not sample its trace is still the parent.
			name:             "an unsampled params._meta trace context is still the span's parent",
			exporting:        true,
			meta:             map[string]any{"traceparent": "00-" + metaTraceID + "-" + metaSpanID + "-00"},
			wantSpan:         true,
			wantMetaParent:   true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// The tracestate beside it must not join the trace in the headers.
			name:             "a malformed params._meta traceparent falls back to the HTTP headers",
			exporting:        true,
			inbound:          true,
			meta:             map[string]any{"traceparent": "00-" + metaTraceID + "-" + metaSpanID, "tracestate": "meta=state"},
			wantSpan:         true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			name:             "a params._meta traceparent that is not a string falls back to the HTTP headers",
			exporting:        true,
			inbound:          true,
			meta:             map[string]any{"traceparent": map[string]any{"value": metaParent}, "tracestate": "meta=state"},
			wantSpan:         true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// A fixed W3C propagator would ignore the inbound header and send traceparent.
			name:             "OTEL_PROPAGATORS selects the format read and sent",
			exporting:        true,
			propagators:      "b3",
			inbound:          true,
			wantSpan:         true,
			wantRESTRequests: 1,
			wantRESTContext:  spanContext,
		},
		{
			// Like an inherited credential, the caller's tracestate and baggage
			// must not reach a destination the caller selects.
			name:             "a per-call base_url receives no trace context",
			exporting:        true,
			callBaseURL:      true,
			inbound:          true,
			wantSpan:         true,
			wantRESTRequests: 1,
		},
		{
			// With no OTEL_* variable set, the REST request is what it was before tracing.
			name:             "without export and inbound trace context the REST request carries none",
			wantRESTRequests: 1,
		},
		{
			// A hop that does not export must leave a gap in the trace, not split it.
			name:             "without export the inbound trace context is forwarded unchanged",
			inbound:          true,
			wantRESTRequests: 1,
			wantRESTContext:  callerContext,
		},
		{
			// A recording provider is installed here to prove the middleware is absent.
			name:             "OTEL_PROPAGATORS=none without export traces and forwards nothing",
			exporting:        true,
			propagators:      "none",
			inbound:          true,
			wantRESTRequests: 1,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			resetTracing(t)
			exporter := tracetest.NewInMemoryExporter()
			var provider trace.TracerProvider = noop.NewTracerProvider()
			if tc.exporting {
				// The sampler is fixed so an ambient OTEL_TRACES_SAMPLER cannot drop the span.
				provider = sdktrace.NewTracerProvider(sdktrace.WithSyncer(exporter), sdktrace.WithSampler(sdktrace.AlwaysSample()))
			}
			otel.SetTracerProvider(provider)
			// Export stays disabled so the provider above remains global; the
			// bootstrap still installs the propagator and decides whether tool
			// calls are traced.
			t.Setenv("OTEL_PROPAGATORS", tc.propagators)
			shutdown, err := cotel.Bootstrap(context.Background(), false, "")
			require.NoError(t, err)
			t.Cleanup(func() { require.NoError(t, shutdown(context.Background())) })

			// contextHeaders are the headers that carry a trace context in the
			// row's format. The caller's tracestate and baggage travel with a
			// W3C context the caller started.
			contextHeaders := func(traceID, spanID string) map[string]string {
				if tc.propagators == "b3" {
					return map[string]string{"B3": traceID + "-" + spanID + "-1"}
				}
				headers := map[string]string{"Traceparent": "00-" + traceID + "-" + spanID + "-01"}
				if tc.inbound {
					headers["Tracestate"] = "vendor=opaque"
					headers["Baggage"] = "tenant=acme"
				}
				return headers
			}

			var mu sync.Mutex
			var restHeaders []http.Header
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()
				restHeaders = append(restHeaders, r.Header.Clone())
				mu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(cmp.Or(tc.upstreamStatus, http.StatusOK))
				_, _ = w.Write([]byte(`{}`))
			}))
			defer upstream.Close()
			metrics := NewMetrics()
			opts := Options{BaseURL: upstream.URL, Org: "tester", Metrics: metrics}
			arguments := map[string]any{}
			maps.Copy(arguments, tc.arguments)
			if tc.callBaseURL {
				opts.BaseURL = ""
				arguments["base_url"] = upstream.URL
				arguments["token"] = "argument-token"
			}
			server, err := BuildServer([]byte(synthSpec), opts)
			require.NoError(t, err)
			ts := httptest.NewServer(NewHandler(server))
			defer ts.Close()

			params := map[string]any{"name": cmp.Or(tc.tool, tool), "arguments": arguments}
			if tc.method != "" {
				params = map[string]any{}
			}
			if tc.meta != nil {
				params["_meta"] = tc.meta
			}
			req, err := http.NewRequest(http.MethodPost, ts.URL, bytes.NewReader(jsonrpcRequest(1, cmp.Or(tc.method, "tools/call"), params)))
			require.NoError(t, err)
			req.Header.Set("Content-Type", "application/json")
			req.Header.Set("Accept", "application/json, text/event-stream")
			req.Header.Set("Authorization", "Bearer inbound-bearer")
			if tc.inbound {
				for name, value := range contextHeaders(inboundTraceID, inboundSpanID) {
					req.Header.Set(name, value)
				}
			}
			resp, err := http.DefaultClient.Do(req)
			require.NoError(t, err)
			defer resp.Body.Close()
			body, err := io.ReadAll(resp.Body)
			require.NoError(t, err)
			require.Equal(t, http.StatusOK, resp.StatusCode)
			require.Len(t, decodeToolList(t, body), tc.wantTools, "tools listed")

			mu.Lock()
			defer mu.Unlock()
			require.Len(t, restHeaders, tc.wantRESTRequests, "NICo REST requests")
			gotRESTContext := map[string]string{}
			for _, headers := range restHeaders {
				for _, name := range []string{"Traceparent", "Tracestate", "Baggage", "B3"} {
					value := headers.Get(name)
					if value != "" {
						gotRESTContext[name] = value
					}
				}
			}
			wantRESTContext := map[string]string{}
			spans := exporter.GetSpans()
			if !tc.wantSpan {
				require.Empty(t, spans)
				if tc.wantRESTContext == callerContext {
					wantRESTContext = contextHeaders(inboundTraceID, inboundSpanID)
				}
				require.Equal(t, wantRESTContext, gotRESTContext)
				return
			}
			require.Len(t, spans, 1)
			span := spans[0]
			require.Equal(t, "tools/call "+tool, span.Name)
			require.Equal(t, trace.SpanKindServer, span.SpanKind)
			// The exact attribute set, the empty status description, and the
			// absence of events together prove no argument, token, or error
			// text is recorded.
			wantAttributes := []attribute.KeyValue{
				attribute.String("mcp.method.name", "tools/call"),
				attribute.String("gen_ai.operation.name", "execute_tool"),
				attribute.String("gen_ai.tool.name", tool),
			}
			wantStatus := sdktrace.Status{Code: codes.Unset}
			// A span fails exactly when the tool call metric counts an error.
			wantResult := "success"
			if tc.wantErrorType != "" {
				wantAttributes = append(wantAttributes, attribute.String("error.type", tc.wantErrorType))
				wantStatus = sdktrace.Status{Code: codes.Error}
				wantResult = "error"
			}
			require.ElementsMatch(t, wantAttributes, span.Attributes)
			require.Equal(t, wantStatus, span.Status)
			require.Empty(t, span.Events)
			require.Equal(t, 1.0, testutil.ToFloat64(metrics.toolCalls.WithLabelValues(tool, wantResult)))
			// The caller still gets the tool's own answer: its result, or the
			// JSON-RPC error of a call the SDK rejects.
			var answer struct {
				Result *rpcToolCallResult `json:"result"`
				Error  *struct {
					Code int64 `json:"code"`
				} `json:"error"`
			}
			require.NoError(t, json.Unmarshal(body, &answer))
			switch tc.wantErrorType {
			case "", "tool_error":
				require.NotNil(t, answer.Result, "the answer has no result: %s", body)
				require.Equal(t, tc.wantErrorType != "", answer.Result.IsError)
				require.NotEmpty(t, firstText(*answer.Result))
			default:
				require.NotNil(t, answer.Error, "the answer has no JSON-RPC error: %s", body)
				require.Equal(t, tc.wantErrorType, strconv.FormatInt(answer.Error.Code, 10))
			}

			switch {
			case tc.wantMetaParent:
				require.Equal(t, metaTraceID, span.SpanContext.TraceID().String())
				require.Equal(t, metaSpanID, span.Parent.SpanID().String())
				require.True(t, span.Parent.IsRemote())
			case tc.inbound:
				require.Equal(t, inboundTraceID, span.SpanContext.TraceID().String())
				require.Equal(t, inboundSpanID, span.Parent.SpanID().String())
				require.True(t, span.Parent.IsRemote())
			default:
				require.False(t, span.Parent.IsValid(), "a call with no inbound trace context starts a trace")
			}
			if tc.wantRESTContext == spanContext {
				wantRESTContext = contextHeaders(span.SpanContext.TraceID().String(), span.SpanContext.SpanID().String())
			}
			if tc.wantMetaParent {
				// Only the tracestate that came in params._meta travels on.
				wantRESTContext = map[string]string{"Traceparent": "00-" + metaTraceID + "-" + span.SpanContext.SpanID().String() + "-01"}
				state, ok := tc.meta["tracestate"].(string)
				if ok {
					wantRESTContext["Tracestate"] = state
				}
			}
			require.Equal(t, wantRESTContext, gotRESTContext)
		})
	}
}

// TestToolCallErrorType protects the fallback that keeps error.type bounded
// for failures the MCP handler cannot produce in a test.
func TestToolCallErrorType(t *testing.T) {
	for _, tc := range []struct {
		name   string
		result mcp.Result
		err    error
		want   string
	}{
		// Error text never becomes an attribute value.
		{name: "error without a JSON-RPC code", err: errors.New("dial tcp 10.0.0.1:8388: connection refused"), want: "_OTHER"},
		// A missing result fails the span and counts as an error in the tool call metric.
		{name: "no result and no error", want: "_OTHER"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			require.Equal(t, tc.want, toolCallErrorType(tc.result, tc.err))
		})
	}
}
