// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package error

import (
	"testing"

	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

func TestWrapErr(t *testing.T) {
	for _, tc := range []struct {
		name     string
		resource *errdetails.ResourceInfo
	}{
		{name: "plain conflict"},
		{name: "resource identity", resource: &errdetails.ResourceInfo{ResourceType: "event_rule", ResourceName: "550e8400-e29b-41d4-a716-446655440000"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			wire := status.New(codes.AlreadyExists, "name exists")
			if tc.resource != nil {
				var err error
				wire, err = wire.WithDetails(tc.resource)
				require.NoError(t, err)
			}
			wrapped := WrapErr(wire.Err())
			// Exercise Temporal failure serialization, rather than only the local error.
			codec := temporal.GetDefaultFailureConverter()
			restored := codec.FailureToError(codec.ErrorToFailure(wrapped))
			var applicationErr *temporal.ApplicationError
			require.ErrorAs(t, restored, &applicationErr)
			require.Equal(t, ErrTypeNICoAlreadyExists, applicationErr.Type())
			require.True(t, applicationErr.NonRetryable())
			require.Equal(t, tc.resource != nil, applicationErr.HasDetails())
			if tc.resource != nil {
				var resource *errdetails.ResourceInfo
				require.NoError(t, applicationErr.Details(&resource))
				require.Equal(t, tc.resource.GetResourceType(), resource.GetResourceType())
				require.Equal(t, tc.resource.GetResourceName(), resource.GetResourceName())
			}
		})
	}
}
