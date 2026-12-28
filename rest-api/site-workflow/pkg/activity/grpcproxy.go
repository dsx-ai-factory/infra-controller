// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"errors"

	"go.temporal.io/sdk/temporal"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cloudutils "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
)

// jsonInvoker is the connected backend client the proxy activity calls. Both
// CoreGrpcClient and FlowGrpcClient satisfy it.
type jsonInvoker interface {
	InvokeJSON(ctx context.Context, method string, reqJSON []byte) ([]byte, error)
}

// ManageCoreProxy is the activity wrapper for the generic NICo Core gRPC proxy.
type ManageCoreProxy struct {
	coreGrpcAtomicClient *client.CoreGrpcAtomicClient
	// secretKey decrypts the redacted secret fields carried in
	// grpcproxy.Request.EncryptedSecrets and encrypts those returned under
	// grpcproxy.EncryptedSecretsKey. It is the shared site key (the
	// site/cluster ID), matching the key the cloud uses.
	secretKey string
}

// NewManageCoreProxy returns a new ManageCoreProxy bound to the Core gRPC client
// and the site secret key used to decrypt redacted request fields and encrypt
// redacted response fields.
func NewManageCoreProxy(coreGrpcClient *client.CoreGrpcAtomicClient, secretKey string) ManageCoreProxy {
	return ManageCoreProxy{
		coreGrpcAtomicClient: coreGrpcClient,
		secretKey:            secretKey,
	}
}

// InvokeCoreGRPCOnSite proxies a single Core gRPC call described by req.
//
// The method name is the Temporal activity type, so it must stay stable even
// though the body is shared with the Flow proxy.
func (m *ManageCoreProxy) InvokeCoreGRPCOnSite(ctx context.Context, req grpcproxy.Request) (grpcproxy.Response, error) {
	grpcClient := m.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return grpcproxy.Response{}, client.ErrCoreGrpcClientNotConnected
	}
	return invokeGRPCProxyOnSite(ctx, grpcproxy.Core, "InvokeCoreGRPCOnSite", grpcClient, m.secretKey, req)
}

// ManageFlowProxy is the activity wrapper for the generic Flow gRPC proxy.
type ManageFlowProxy struct {
	flowGrpcAtomicClient *client.FlowGrpcAtomicClient
	// secretKey decrypts the redacted secret fields carried in
	// grpcproxy.Request.EncryptedSecrets and encrypts those returned under
	// grpcproxy.EncryptedSecretsKey. It is the shared site key (the
	// site/cluster ID), matching the key the cloud uses.
	secretKey string
}

// NewManageFlowProxy returns a new ManageFlowProxy bound to the Flow gRPC
// client and the site secret key used to decrypt redacted request fields and
// encrypt redacted response fields.
func NewManageFlowProxy(flowGrpcClient *client.FlowGrpcAtomicClient, secretKey string) ManageFlowProxy {
	return ManageFlowProxy{
		flowGrpcAtomicClient: flowGrpcClient,
		secretKey:            secretKey,
	}
}

// InvokeFlowGRPCOnSite proxies a single Flow gRPC call described by req.
//
// The method name is the Temporal activity type, so it must stay stable even
// though the body is shared with the Core proxy.
func (m *ManageFlowProxy) InvokeFlowGRPCOnSite(ctx context.Context, req grpcproxy.Request) (grpcproxy.Response, error) {
	grpcClient := m.flowGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return grpcproxy.Response{}, client.ErrFlowGrpcClientNotConnected
	}
	return invokeGRPCProxyOnSite(ctx, grpcproxy.Flow, "InvokeFlowGRPCOnSite", grpcClient, m.secretKey, req)
}

// invokeGRPCProxyOnSite performs one proxied call against an already-connected
// backend. Any redacted secret fields are decrypted and merged back into the
// request before it leaves the site agent, and the response fields the caller
// named are redacted and encrypted before the response reaches Temporal. The
// request and response bodies are intentionally never logged because they may
// contain secrets (e.g. BMC credential passwords); only the method is.
func invokeGRPCProxyOnSite(
	ctx context.Context,
	backend grpcproxy.Backend,
	activityName string,
	grpcClient jsonInvoker,
	secretKey string,
	req grpcproxy.Request,
) (grpcproxy.Response, error) {
	logger := activityLogger(ctx, activityName).Str("Method", req.FullMethod).Logger()
	logger.Info().Msg("Starting activity")

	reqJSON := req.RequestJSON
	if len(req.EncryptedSecrets) > 0 {
		secretsJSON, err := cloudutils.TryDecryptData(req.EncryptedSecrets, secretKey)
		if err != nil {
			logger.Warn().Err(err).Msg("Failed to decrypt request secrets")
			return grpcproxy.Response{}, swe.WrapErr(err)
		}
		merged, err := grpcproxy.MergeSecrets(reqJSON, secretsJSON)
		if err != nil {
			logger.Warn().Err(err).Msg("Failed to merge request secrets")
			return grpcproxy.Response{}, swe.WrapErr(err)
		}
		reqJSON = merged
	}

	respJSON, err := grpcClient.InvokeJSON(ctx, req.FullMethod, reqJSON)
	if err != nil {
		logger.Warn().Err(err).Msgf("Failed to proxy %s gRPC call", backend.Label)
		// A missing local descriptor means the backend was never called. Preserve
		// that distinction before Temporal serialization loses the sentinel.
		if errors.Is(err, client.ErrUnknownProxyMethod) {
			return grpcproxy.Response{}, temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeNICoUnimplemented, err)
		}
		return grpcproxy.Response{}, swe.WrapErr(err)
	}

	resp := grpcproxy.Response{ResponseJSON: respJSON}
	if len(req.ResponseSecretFields) > 0 {
		redacted, secretsJSON, err := grpcproxy.RedactSecrets(respJSON, req.ResponseSecretFields)
		if err != nil {
			logger.Warn().Err(err).Msg("Failed to redact response secrets")
			return grpcproxy.Response{}, swe.WrapErr(err)
		}
		resp.ResponseJSON = redacted
		if len(secretsJSON) > 0 {
			attached, err := grpcproxy.AttachEncryptedSecrets(redacted, cloudutils.EncryptData(secretsJSON, secretKey))
			if err != nil {
				logger.Warn().Err(err).Msg("Failed to attach response secrets")
				return grpcproxy.Response{}, swe.WrapErr(err)
			}
			resp.ResponseJSON = attached
		}
	}

	logger.Info().Msg("Completed activity")
	return resp, nil
}
