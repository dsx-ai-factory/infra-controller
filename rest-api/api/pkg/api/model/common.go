// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"google.golang.org/protobuf/types/known/timestamppb"

	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

// noNULTextRule rejects invalid UTF-8 and NUL bytes while allowing optional empty text.
var noNULTextRule = validation.NewStringRule(func(value string) bool {
	return flowvalidation.ValidateText(value) == nil
}, "must be valid UTF-8 and must not contain NUL bytes")

const (
	// unknownEnumValue marks a response enum unrecognized by this REST version.
	unknownEnumValue = "Unknown"

	// DeletionRequestAcceptedMessage is returned when an asynchronous delete has
	// been accepted for processing.
	DeletionRequestAcceptedMessage = "Deletion request was accepted"
)

// APIDeletionAcceptedResponse is the JSON body for accepted async DELETE requests.
type APIMessageResponse struct {
	Message string `json:"message"`
}

// APILabelGetAllRequest contains the optional scope for a label list query.
type APILabelGetAllRequest struct {
	SiteID string `query:"siteId"`
}

// NewAPIDeletionAcceptedResponse returns the JSON body for accepted async deletes.
func NewAPIDeletionAcceptedResponse() APIMessageResponse {
	return APIMessageResponse{
		Message: DeletionRequestAcceptedMessage,
	}
}

// APILabels is a response label map that serializes nil as an empty JSON object.
// Request and database models retain their own nil semantics.
// Response fields using this type must not use omitempty.
type APILabels map[string]string

// MarshalJSON encodes labels as an object, including when the map is nil.
func (labels APILabels) MarshalJSON() ([]byte, error) {
	if labels == nil {
		return []byte("{}"), nil
	}
	return json.Marshal(map[string]string(labels))
}

func timePtrToProto(t *time.Time) *timestamppb.Timestamp {
	if t == nil {
		return nil
	}
	return timestamppb.New(*t)
}

func timePtrFromProto(t *timestamppb.Timestamp) *time.Time {
	if t == nil {
		return nil
	}
	v := t.AsTime().UTC()
	return &v
}
