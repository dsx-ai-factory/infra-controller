// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package temporal provides Temporal client configuration shared by every
// binary in the repo, so all clients agree on the payload converter and all
// of them attach the OpenTelemetry tracing interceptor consistently.
package temporal

import (
	"context"
	"crypto/tls"
	"fmt"
	"strings"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/trace"
	tsdkClient "go.temporal.io/sdk/client"
	"go.temporal.io/sdk/contrib/opentelemetry"
	tsdkConverter "go.temporal.io/sdk/converter"
	"go.temporal.io/sdk/interceptor"
	tsdkLog "go.temporal.io/sdk/log"
	"go.temporal.io/sdk/workflow"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
)

// DataConverter returns the composite payload converter shared by every
// Temporal client in the repo. Producers and consumers must agree on it.
func DataConverter() tsdkConverter.DataConverter {
	return tsdkConverter.NewCompositeDataConverter(
		tsdkConverter.NewNilPayloadConverter(),
		tsdkConverter.NewByteSlicePayloadConverter(),
		tsdkConverter.NewProtoJSONPayloadConverterWithOptions(tsdkConverter.ProtoJSONPayloadConverterOptions{
			AllowUnknownFields: true,
		}),
		tsdkConverter.NewProtoPayloadConverter(),
		tsdkConverter.NewJSONPayloadConverter(),
	)
}

// ClientOptions assembles the Temporal client options shared by all services:
// host/port, TLS, the composite data converter, and — when tracing is
// active — the OpenTelemetry interceptor so workflow starts and worker
// executions join the trace. It deliberately accepts primitive connection
// data instead of importing application configuration packages.
func ClientOptions(hostPort, namespace string, tlsConfig *tls.Config, logger tsdkLog.Logger) (tsdkClient.Options, error) {
	opts := tsdkClient.Options{
		HostPort:  hostPort,
		Namespace: namespace,
		ConnectionOptions: tsdkClient.ConnectionOptions{
			TLS: tlsConfig,
		},
		DataConverter: DataConverter(),
		Logger:        logger,
	}

	return ConfigureClientOptions(opts)
}

// ConfigureClientOptions adds the shared converter when absent and appends the
// tracing interceptor after Bootstrap has enabled transport instrumentation.
// This preserves workflow trace context even when the process does not export
// spans locally.
func ConfigureClientOptions(opts tsdkClient.Options) (tsdkClient.Options, error) {
	if opts.DataConverter == nil {
		opts.DataConverter = DataConverter()
	}
	tracing, err := TracingInterceptor()
	if err != nil {
		return opts, err
	}
	if tracing != nil {
		opts.Interceptors = append(opts.Interceptors, tracing)
	}
	return opts, nil
}

// TracingInterceptor returns the OpenTelemetry Temporal interceptor once
// Bootstrap has enabled transport instrumentation, and nil otherwise. The
// value satisfies both the client and the worker interceptor interfaces, so a
// worker attaches the same instrumentation as the client it polls through.
// Each run of a cron workflow starts its own trace.
func TracingInterceptor() (interceptor.Interceptor, error) {
	if !cotel.TransportEnabled() {
		return nil, nil
	}

	// The first interceptor we define here is for all workflows except cron.
	options := opentelemetry.TracerOptions{
		TextMapPropagator: otel.GetTextMapPropagator(),
		// Open workflows carry the tracing header written under the previous
		// propagator configuration. A header the current propagator cannot
		// read must start a new root, not fail the workflow task.
		AllowInvalidParentSpans: true,
	}
	otelInterceptor, err := opentelemetry.NewTracingInterceptor(options)
	if err != nil {
		return nil, fmt.Errorf("failed to create Temporal tracing interceptor: %w", err)
	}

	// The second interceptor we define here is only for cron workflows.
	// NOTE: Temporal copies the start header to every run of a cron, so all runs
	// would otherwise join the trace of the span that registered it. Clear the
	// run span's parent rather than pass trace.WithNewRoot: a tracer without a
	// recording provider ignores that option and would forward the stored
	// trace. With a recording provider, activities still propagate the run's
	// trace and baggage. Without one, the run forwards no trace context; crons
	// are registered without baggage, so none is lost.
	options.SpanStarter = func(ctx context.Context, tracer trace.Tracer, name string, opts ...trace.SpanStartOption) trace.Span {
		if strings.HasPrefix(name, "RunWorkflow:") {
			ctx = trace.ContextWithSpanContext(ctx, trace.SpanContext{})
		}
		_, span := tracer.Start(ctx, name, opts...)
		return span
	}
	cronInterceptor, err := opentelemetry.NewTracingInterceptor(options)
	if err != nil {
		return nil, fmt.Errorf("failed to create Temporal cron tracing interceptor: %w", err)
	}
	return &tracingMultiInterceptor{Interceptor: otelInterceptor, cron: cronInterceptor}, nil
}

// tracingMultiInterceptor routes cron workflow runs to the interceptor that starts
// a new trace per run.
type tracingMultiInterceptor struct {
	interceptor.Interceptor
	cron interceptor.WorkerInterceptor
}

func (t *tracingMultiInterceptor) InterceptWorkflow(ctx workflow.Context, next interceptor.WorkflowInboundInterceptor) interceptor.WorkflowInboundInterceptor {
	if workflow.GetInfo(ctx).CronSchedule != "" {
		return t.cron.InterceptWorkflow(ctx, next)
	}
	return t.Interceptor.InterceptWorkflow(ctx, next)
}
