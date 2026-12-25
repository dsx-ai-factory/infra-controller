// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"testing"

	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"go.opentelemetry.io/otel/trace"
	sdkactivity "go.temporal.io/sdk/activity"
	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/testsuite"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cloudutils "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/util"
)

func TestInvokeGRPCProxyOnSite(t *testing.T) {
	cases := []struct {
		name         string
		err          error
		errType      string
		nonRetryable bool
	}{
		{
			name:         "missing local descriptor remains typed across Temporal",
			err:          fmt.Errorf("%w: FutureMethod", client.ErrUnknownProxyMethod),
			errType:      swe.ErrTypeNICoUnimplemented,
			nonRetryable: true,
		},
		{
			name:         "gRPC failed precondition remains typed across Temporal",
			err:          status.Error(codes.FailedPrecondition, "task cannot be cancelled"),
			errType:      swe.ErrTypeNICoFailedPrecondition,
			nonRetryable: true,
		},
		{name: "unrelated local error is not reported as unsupported", err: errors.New("invalid request JSON")},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := invokeGRPCProxyOnSite(context.Background(), grpcproxy.Core, "InvokeCoreGRPCOnSite",
				proxyStubInvoker{err: tc.err}, "", grpcproxy.Request{FullMethod: "/forge.Forge/FutureMethod", RequestJSON: []byte(`{}`)})
			require.Error(t, err)

			// REST receives a deserialized Temporal error, not the original sentinel.
			converter := temporal.NewDefaultFailureConverter(temporal.DefaultFailureConverterOptions{})
			decoded := converter.FailureToError(converter.ErrorToFailure(err))
			var applicationErr *temporal.ApplicationError
			require.ErrorAs(t, decoded, &applicationErr)
			assert.Equal(t, tc.errType, applicationErr.Type())
			assert.Equal(t, tc.nonRetryable, applicationErr.NonRetryable())
		})
	}

	responseCases := []struct {
		name           string
		backendResp    string
		wantRedacted   string
		wantCiphertext bool
		requestSecrets []byte
		wantErr        bool
	}{
		{
			name:           "named response field reaches Temporal only as ciphertext the cloud can merge back",
			backendResp:    `{"vendor":"Nvidia","components":[{"url":"https://firmware.example.invalid/fw.bin?sig=synthetic-secret"}]}`,
			wantRedacted:   `{"vendor":"Nvidia","components":"[REDACTED]"}`,
			wantCiphertext: true,
		},
		{
			name:         "response without the named field is returned unchanged",
			backendResp:  `{"vendor":"Nvidia"}`,
			wantRedacted: `{"vendor":"Nvidia"}`,
		},
		{name: "response that is not a JSON object fails the activity", backendResp: `[]`, wantErr: true},
		{name: "undecryptable request secrets fail the activity", backendResp: `{}`, requestSecrets: []byte("not ciphertext from this site"), wantErr: true},
	}
	for _, tc := range responseCases {
		t.Run(tc.name, func(t *testing.T) {
			const secretKey = "site-1"

			resp, err := invokeGRPCProxyOnSite(context.Background(), grpcproxy.Core, "InvokeCoreGRPCOnSite",
				proxyStubInvoker{resp: []byte(tc.backendResp)}, secretKey,
				grpcproxy.Request{FullMethod: "/forge.Forge/UpsertHostFirmwareConfig", RequestJSON: []byte(`{}`), EncryptedSecrets: tc.requestSecrets, ResponseSecretFields: []string{"components"}})
			if tc.wantErr {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)

			converter := util.NewTemporalDataConverter()
			payloads, err := converter.ToPayloads(resp)
			require.NoError(t, err)
			assert.NotContains(t, payloads.String(), "synthetic-secret")

			// A workflow worker that predates response redaction decodes the
			// activity result into this shape before returning it to the cloud.
			var forwarded struct {
				ResponseJSON json.RawMessage `json:"responseJson,omitempty"`
			}
			require.NoError(t, converter.FromPayloads(payloads, &forwarded))

			redacted, ciphertext, err := grpcproxy.DetachEncryptedSecrets(forwarded.ResponseJSON)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantRedacted, string(redacted))
			require.Equal(t, tc.wantCiphertext, len(ciphertext) > 0)

			var secretsJSON []byte
			if tc.wantCiphertext {
				secretsJSON, err = cloudutils.TryDecryptData(ciphertext, secretKey)
				require.NoError(t, err)
			}
			merged, err := grpcproxy.MergeSecrets(redacted, secretsJSON)
			require.NoError(t, err)
			assert.JSONEq(t, tc.backendResp, string(merged))
		})
	}

	correlationCases := []struct {
		name        string
		spanContext trace.SpanContext
		backendErr  error
		outcome     string
		level       string
	}{
		{
			name: "traced failure joins the backend warning to the workflow",
			spanContext: trace.NewSpanContext(trace.SpanContextConfig{
				TraceID: trace.TraceID{1},
				SpanID:  trace.SpanID{2},
			}),
			backendErr: status.Error(codes.NotFound, "domain not found"),
			outcome:    "Failed to proxy Core gRPC call",
			level:      "warn",
		},
		{
			name:    "untraced success still identifies the owning workflow",
			outcome: "Completed activity",
			level:   "info",
		},
	}
	for _, tc := range correlationCases {
		t.Run(tc.name, func(t *testing.T) {
			const method = "/forge.Forge/Test"
			const activityName = "InvokeCoreGRPCOnSite"
			var logs bytes.Buffer
			previousLogger := log.Logger
			log.Logger = zerolog.New(zerolog.SyncWriter(&logs))
			t.Cleanup(func() { log.Logger = previousLogger })

			var workflowID, runID string
			var attempt int32
			runProxy := func(ctx context.Context) error {
				info := sdkactivity.GetInfo(ctx)
				workflowID, runID, attempt = info.WorkflowExecution.ID, info.WorkflowExecution.RunID, info.Attempt
				if tc.spanContext.IsValid() {
					ctx = trace.ContextWithSpanContext(ctx, tc.spanContext)
				}
				_, err := invokeGRPCProxyOnSite(ctx, grpcproxy.Core, activityName,
					proxyStubInvoker{err: tc.backendErr}, "", grpcproxy.Request{FullMethod: method})
				return err
			}
			var suite testsuite.WorkflowTestSuite
			env := suite.NewTestActivityEnvironment()
			env.RegisterActivity(runProxy)
			_, err := env.ExecuteActivity(runProxy)
			if tc.backendErr != nil {
				require.ErrorContains(t, err, tc.backendErr.Error())
			} else {
				require.NoError(t, err)
			}
			require.NotEmpty(t, workflowID)
			require.NotEmpty(t, runID)
			require.Positive(t, attempt)

			decoder := json.NewDecoder(&logs)
			for _, want := range []struct{ msg, level string }{
				{msg: "Starting activity", level: "info"},
				{msg: tc.outcome, level: tc.level},
			} {
				var entry map[string]any
				require.NoError(t, decoder.Decode(&entry))
				assert.Equal(t, want.msg, entry["message"])
				assert.Equal(t, want.level, entry["level"])
				assert.Equal(t, activityName, entry["Activity"])
				assert.Equal(t, method, entry["Method"])
				assert.Equal(t, workflowID, entry["WorkflowID"])
				assert.Equal(t, runID, entry["RunID"])
				assert.EqualValues(t, attempt, entry["Attempt"])
				if tc.spanContext.IsValid() {
					assert.Equal(t, tc.spanContext.TraceID().String(), entry["trace_id"])
				} else {
					assert.NotContains(t, entry, "trace_id")
				}
			}
		})
	}
}

// proxyStubInvoker supplies a backend response or failure without calling a backend.
type proxyStubInvoker struct {
	resp []byte
	err  error
}

// InvokeJSON returns the response or failure configured by the test.
func (p proxyStubInvoker) InvokeJSON(context.Context, string, []byte) ([]byte, error) {
	return p.resp, p.err
}
