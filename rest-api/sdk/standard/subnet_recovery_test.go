// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

const recoveryID = "497f6eca-6276-4993-bfeb-53cbbbba6f08"

func TestSubnetAPIService_CreateSubnet(t *testing.T) {
	retryableFalse := false
	retryableTrue := true
	for _, tt := range []struct {
		name      string
		status    int
		data      map[string]any
		retryable *bool
	}{
		{name: "unconfirmed claim", status: http.StatusInternalServerError, data: map[string]any{"id": recoveryID}, retryable: &retryableFalse},
		{name: "timeout retains the original identity", status: http.StatusGatewayTimeout, data: map[string]any{"id": recoveryID}, retryable: &retryableFalse},
		{name: "lost Site reply retains the original identity", status: http.StatusServiceUnavailable, data: map[string]any{"id": recoveryID}, retryable: &retryableFalse},
		{name: "busy admission has no subnet identity", status: http.StatusConflict, retryable: &retryableTrue},
		{name: "duplicate name identifies the existing subnet", status: http.StatusConflict, data: map[string]any{"id": recoveryID}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			checkSDKRecoveryError(t, tt.status, http.MethodPost, "/v2/org/test-org/nico/subnet", tt.data, tt.retryable,
				func(client *APIClient) (*http.Response, error) {
					_, response, err := client.SubnetAPI.CreateSubnet(context.Background(), "test-org").
						SubnetCreateRequest(*NewSubnetCreateRequest("subnet", "vpc", "block", 24)).Execute()
					return response, err
				})
		})
	}
}

func TestSubnetAPIService_DeleteSubnet(t *testing.T) {
	retryable := true
	checkSDKRecoveryError(t, http.StatusServiceUnavailable, http.MethodDelete, "/v2/org/test-org/nico/subnet/"+recoveryID, nil, &retryable,
		func(client *APIClient) (*http.Response, error) {
			_, response, err := client.SubnetAPI.DeleteSubnet(context.Background(), "test-org", recoveryID).Execute()
			return response, err
		})
}

func TestSubnetAPIService_GetSubnet(t *testing.T) {
	checkSDKRecoveryError(t, http.StatusNotFound, http.MethodGet, "/v2/org/test-org/nico/subnet/"+recoveryID, nil, nil,
		func(client *APIClient) (*http.Response, error) {
			_, response, err := client.SubnetAPI.GetSubnet(context.Background(), "test-org", recoveryID).Execute()
			return response, err
		})
}

func TestAllocationAPIService_DeleteAllocation(t *testing.T) {
	retryable := true
	checkSDKRecoveryError(t, http.StatusConflict, http.MethodDelete, "/v2/org/test-org/nico/allocation/"+recoveryID, nil, &retryable,
		func(client *APIClient) (*http.Response, error) {
			_, response, err := client.AllocationAPI.DeleteAllocation(context.Background(), "test-org", recoveryID).Execute()
			return response, err
		})
}

func checkSDKRecoveryError(t *testing.T, status int, method, path string, data map[string]any, retryable *bool, execute func(*APIClient) (*http.Response, error)) {
	t.Helper()
	payload := map[string]any{"source": "nico", "message": "Check the original resource", "data": data}
	if retryable != nil {
		payload["retryable"] = *retryable
	}
	body, marshalErr := json.Marshal(payload)
	require.NoError(t, marshalErr)
	cfg := NewConfiguration()
	cfg.Servers = ServerConfigurations{{URL: "https://example.com"}}
	transport := &subnetRecoveryTransport{status: status, body: string(body)}
	cfg.HTTPClient = &http.Client{Transport: transport}
	response, err := execute(NewAPIClient(cfg))
	require.NotNil(t, transport.request)
	assert.Equal(t, method, transport.request.Method)
	assert.Equal(t, path, transport.request.URL.Path)
	require.NotNil(t, response)
	assert.Equal(t, status, response.StatusCode)
	var apiError *GenericOpenAPIError
	require.ErrorAs(t, err, &apiError)
	decoded, ok := apiError.Model().(NICoAPIError)
	require.True(t, ok)
	assert.Equal(t, data, decoded.Data)
	assert.Equal(t, retryable, decoded.Retryable)
}

type subnetRecoveryTransport struct {
	status  int
	body    string
	request *http.Request
}

func (transport *subnetRecoveryTransport) RoundTrip(request *http.Request) (*http.Response, error) {
	transport.request = request
	return &http.Response{
		StatusCode: transport.status,
		Header:     http.Header{"Content-Type": []string{"application/json"}},
		Body:       io.NopCloser(strings.NewReader(transport.body)),
		Request:    request,
	}, nil
}
