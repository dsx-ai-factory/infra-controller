// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package error

import (
	"go.temporal.io/sdk/temporal"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

var (
	// ErrTypeInvalidRequest is returned when the request is invalid
	ErrTypeInvalidRequest         = "InvalidRequest"
	ErrTypeNICoObjectNotFound     = "NICoObjectNotFound"
	ErrTypeNICoUnimplemented      = "NICoUnimplemented"
	ErrTypeNICoUnavailable        = "NICoUnavailable"
	ErrTypeNICoDeadlineExceeded   = "NICoDeadlineExceeded"
	ErrTypeNICoDenied             = "NICoDenied"
	ErrTypeNICoAlreadyExists      = "NICoAlreadyExists"
	ErrTypeNICoAborted            = "NICoAborted"
	ErrTypeNICoFailedPrecondition = "NICoFailedPrecondition"
	ErrTypeNICoInvalidArgument    = "NICoInvalidArgument"
	ErrTypeNICoResourceExhausted  = "NICoResourceExhausted"

	// Legacy Carbide error type names. Retained so a newer REST can still
	// recognise errors emitted by an older site-workflow version that has
	// not yet been upgraded. Remove once the rollout window has closed.
	ErrTypeCarbideObjectNotFound     = "CarbideObjectNotFound"
	ErrTypeCarbideUnimplemented      = "CarbideUnimplemented"
	ErrTypeCarbideUnavailable        = "CarbideUnavailable"
	ErrTypeCarbideDenied             = "CarbideDenied"
	ErrTypeCarbideAlreadyExists      = "CarbideAlreadyExists"
	ErrTypeCarbideFailedPrecondition = "CarbideFailedPrecondition"
	ErrTypeCarbideInvalidArgument    = "CarbideInvalidArgument"
)

// ObjectNotFoundErrTypes returns the error types treated as "object not found"
// from a Site Agent gRPC call. Both NICo and legacy Carbide names are listed
// so that REST can recognise errors from older site-workflow deployments.
// Remove the Carbide entry once the rollout window has closed.
func ObjectNotFoundErrTypes() []string {
	return []string{ErrTypeNICoObjectNotFound, ErrTypeCarbideObjectNotFound}
}

// UnimplementedOrDeniedErrTypes returns the error types treated as
// "unimplemented or restricted" from a Site Agent gRPC call. Both NICo and
// legacy Carbide names are listed so that REST can recognise errors from
// older site-workflow deployments. Remove the Carbide entries once the
// rollout window has closed.
func UnimplementedOrDeniedErrTypes() []string {
	return []string{
		ErrTypeNICoUnimplemented,
		ErrTypeNICoDenied,
		ErrTypeCarbideUnimplemented,
		ErrTypeCarbideDenied,
	}
}

// AlreadyExistsErrTypes returns the error types treated as "already exists"
// from a Site Agent gRPC call. Both NICo and legacy Carbide names are listed
// so that REST can recognise errors from older site-workflow deployments.
// TODO: Remove the Carbide entry once the rollout window has closed.
func AlreadyExistsErrTypes() []string {
	return []string{ErrTypeNICoAlreadyExists, ErrTypeCarbideAlreadyExists}
}

// FailedPreconditionErrTypes returns the error types treated as
// "failed precondition" from a Site Agent gRPC call. Both NICo and legacy
// Carbide names are listed so that REST can recognise errors from older
// site-workflow deployments. Remove the Carbide entry once the rollout
// window has closed.
func FailedPreconditionErrTypes() []string {
	return []string{ErrTypeNICoFailedPrecondition, ErrTypeCarbideFailedPrecondition}
}

// WrapError accepts an error and checks if it
// can be converted to a gRPC status.
//
// If the error can be converted and the status code matches a
// set of specific codes, it will be "wrapped" in a
// Temporal NewNonRetryableApplicationError.
//
// Otherwise, it returns the original error.
func WrapErr(err error) error {
	status, hasGrpcStatus := status.FromError(err)
	if hasGrpcStatus {
		switch status.Code() {
		case codes.NotFound:
			// If this is a 404 back from NICo, we'll bubble that back up as a custom temporal error.
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoObjectNotFound, err)
		case codes.Unimplemented:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoUnimplemented, err)
		case codes.Unavailable:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoUnavailable, err)
		case codes.DeadlineExceeded:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoDeadlineExceeded, err)
		case codes.PermissionDenied:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoDenied, err)
		case codes.Aborted:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoAborted, err)
		case codes.AlreadyExists:
			// Preserve public resource identity through Temporal's error serialization.
			for _, detail := range status.Details() {
				resource, ok := detail.(*errdetails.ResourceInfo)
				if ok {
					return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoAlreadyExists, err, resource)
				}
			}
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoAlreadyExists, err)
		case codes.FailedPrecondition:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoFailedPrecondition, err)
		case codes.InvalidArgument:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoInvalidArgument, err)
		case codes.ResourceExhausted:
			return temporal.NewNonRetryableApplicationError(err.Error(), ErrTypeNICoResourceExhausted, err)
		}
	}
	return err
}
