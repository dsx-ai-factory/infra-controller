// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protojson"
)

func TestAPIExpectedSwitchCreateRequest_Validate(t *testing.T) {
	emptyString := ""
	validSwitchSerial := "SWITCH123"
	validUsername := "admin"
	validPassword := "password123"

	tests := []struct {
		desc          string
		obj           APIExpectedSwitchCreateRequest
		expectErr     bool
		expectedError string
	}{
		{
			desc: "SwitchSerialNumber with 32 multibyte characters",
			obj: APIExpectedSwitchCreateRequest{
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: strings.Repeat("é", 32),
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
			},
		},
		{
			desc: "SwitchSerialNumber with 33 multibyte characters",
			obj: APIExpectedSwitchCreateRequest{
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: strings.Repeat("é", 33),
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
			},
			expectErr:     true,
			expectedError: "switchSerialNumber: Switch serial number must be 32 characters or less.",
		},
		{
			desc: "ok when all required fields are provided",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: false,
		},
		{
			desc: "ok when required fields and optional fields are provided",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvOsUsername:       cutil.GetPtr("nvosadmin"),
				NvOsPassword:       cutil.GetPtr("nvospass"),
				Labels:             map[string]string{"env": "test", "zone": "us-west-1"},
			},
			expectErr: false,
		},
		{
			desc: "error when BmcMacAddress is missing",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		{
			desc: "error when SwitchSerialNumber is missing",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
			},
			expectErr: true,
		},
		{
			desc: "error when BmcMacAddress is wrong length (too short)",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				BmcMacAddress:      "00:11:22:33:44",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		{
			desc: "error when SwitchSerialNumber is empty",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: emptyString,
			},
			expectErr: true,
		},
		{
			desc: "ok when BMC username exceeds 255 characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: cutil.GetPtr(strings.Repeat("a", 256)),
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: false,
		},
		// Boundary tests for BMC password (max 255 characters)
		{
			desc: "ok when BMC password is exactly 255 characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("a", 255)),
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: false,
		},
		{
			desc: "error when BMC password is 256 characters (over limit)",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("a", 256)),
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		{
			desc: "ok when BMC password is 128 multibyte characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: validSwitchSerial,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 128)),
			},
			expectErr: false,
		},
		{
			desc: "ok when BMC password is 255 multibyte characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: validSwitchSerial,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 255)),
			},
			expectErr: false,
		},
		{
			desc: "error when BMC password is 256 multibyte characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: validSwitchSerial,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 256)),
			},
			expectErr: true,
		},
		// Boundary tests for switch serial number (max 32 characters)
		{
			desc: "ok when switch serial number is exactly 32 characters",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: strings.Repeat("a", 32),
			},
			expectErr: false,
		},
		{
			desc: "error when switch serial number is 33 characters (over limit)",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: strings.Repeat("a", 33),
			},
			expectErr: true,
		},
		{
			desc: "ok when optional fields are empty",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &emptyString,
				DefaultBmcPassword: &emptyString,
				SwitchSerialNumber: validSwitchSerial,
				Labels:             map[string]string{},
			},
			expectErr: false,
		},
		{
			desc: "error when SiteID is empty string",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		{
			desc: "ok when SiteID is valid UUID",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: false,
		},
		{
			desc: "error when SiteID is invalid UUID",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "not-a-valid-uuid",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		{
			desc: "error when SiteID is partially valid UUID",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
			},
			expectErr: true,
		},
		// BmcIpAddress validation tests
		{
			desc: "error when BmcIpAddress is unspecified",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("0.0.0.0"),
			},
			expectErr: true,
		},
		{
			desc: "valid IPv4 BmcIpAddress",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("192.168.1.10"),
			},
			expectErr: false,
		},
		{
			desc: "valid IPv6 BmcIpAddress",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("2001:db8::1"),
			},
			expectErr: false,
		},
		{
			desc: "invalid BmcIpAddress",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("not-an-ip"),
			},
			expectErr: true,
		},
		{
			desc: "empty BmcIpAddress (pointer set, value empty)",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       &emptyString,
			},
			expectErr: true,
		},
		{
			desc: "nil BmcIpAddress (default)",
			obj: APIExpectedSwitchCreateRequest{
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "02:00:00:00:10:01"}},
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				BmcIpAddress:       nil,
			},
			expectErr: false,
		},
		// NvosInterfaces validation tests
		{
			desc: "ok when NvosInterfaces entries are valid MACs",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00:11:22:33:44:77"}},
			},
			expectErr: false,
		},
		{
			desc: "error when NvosInterfaces entry is not a MAC",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "not-a-mac"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces entry MAC is empty",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: ""}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces is an empty list",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{},
			},
			expectErr: true,
		},
		{
			desc: "error when only deprecated NvosMacAddresses is provided",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosMacAddresses:   json.RawMessage(`["invalid", "invalid"]`),
			},
			expectErr: true,
		},
		{
			desc: "structured NVOS field is accepted alongside ignored legacy data",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}},
				NvosMacAddresses:   json.RawMessage(`{"ignored":true}`),
			},
			expectErr: false,
		},
		{
			desc: "error when NvosInterfaces has duplicate MACs (case-insensitive)",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:1A"}, {MacAddress: "00:11:22:33:44:1a"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces MACs duplicate across separator styles",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00-11-22-33-44-66"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces entry MAC is not in the published 6-octet format",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "0011.2233.4455"}},
			},
			expectErr: true,
		},
		// primary-marker validation tests
		{
			desc: "ok when a single NvosInterfaces entry is marked primary",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00:11:22:33:44:77", IsPrimary: true}},
			},
			expectErr: false,
		},
		{
			desc: "error when more than one NvosInterfaces entry is marked primary",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IsPrimary: true}, {MacAddress: "00:11:22:33:44:77", IsPrimary: true}},
			},
			expectErr: true,
		},
		// NvosInterface IP address validation tests
		{
			desc: "error when NvosInterface ip address is not a valid IP address",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IPAddress: cutil.GetPtr("not-an-ip")}},
			},
			expectErr: true,
		},
		{
			desc: "ok when single implicit primary port with IPv4 address",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IPAddress: cutil.GetPtr("192.168.1.10")}},
			},
			expectErr: false,
		},
		{
			desc: "ok when single explicit primary port with IPv6 address",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IPAddress: cutil.GetPtr("2001:db8::10"), IsPrimary: true}},
			},
			expectErr: false,
		},
		{
			desc: "error when address on first of multiple ports",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IPAddress: cutil.GetPtr("192.168.1.10")}, {MacAddress: "00:11:22:33:44:77"}},
			},
			expectErr: true,
		},
		{
			desc: "error when address on second of multiple ports",
			obj: APIExpectedSwitchCreateRequest{
				SiteID:             "550e8400-e29b-41d4-a716-446655440000",
				BmcMacAddress:      "00:11:22:33:44:55",
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				SwitchSerialNumber: validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00:11:22:33:44:77", IPAddress: cutil.GetPtr("192.168.1.10")}},
			},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			if tc.expectedError != "" {
				assert.EqualError(t, err, tc.expectedError)
			}
			assert.Equal(t, tc.expectErr, err != nil)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestNewAPIExpectedSwitch(t *testing.T) {
	bmcIP := "192.168.1.10"
	dbES := &cdbm.ExpectedSwitch{
		BmcMacAddress:         "00:11:22:33:44:55",
		SwitchSerialNumber:    "SWITCH123",
		BmcIpAddress:          &bmcIP,
		NvosMacAddresses:      []string{"00:11:22:33:44:66", "00:11:22:33:44:77"},
		NvosPrimaryMacAddress: cutil.GetPtr("00:11:22:33:44:77"),
		Labels:                map[string]string{"env": "test", "zone": "us-west-1"},
		Created:               cdb.GetCurTime(),
		Updated:               cdb.GetCurTime(),
	}

	tests := []struct {
		desc           string
		dbObj          *cdbm.ExpectedSwitch
		coreObj        *corev1.ExpectedSwitch
		wantInterfaces APINvosInterfaces
	}{
		{
			desc:  "test creating API ExpectedSwitch",
			dbObj: dbES,
			wantInterfaces: APINvosInterfaces{
				{
					MacAddress: "00:11:22:33:44:66",
					IsPrimary:  false,
				},
				{
					MacAddress: "00:11:22:33:44:77",
					IsPrimary:  true,
				},
			},
		},
		{
			desc: "report Core address on its sole NVOS interface",
			coreObj: &corev1.ExpectedSwitch{
				NvosInterfaces: []*corev1.ExpectedNvosInterface{{MacAddress: "02:00:00:00:00:01"}},
				NvosIpAddress:  cutil.GetPtr("2001:db8::20"),
			},
			wantInterfaces: APINvosInterfaces{{
				MacAddress: "02:00:00:00:00:01",
				IsPrimary:  true,
				IPAddress:  cutil.GetPtr("2001:db8::20"),
			}},
		},
		{
			desc: "single Core interface without an address reports null",
			coreObj: &corev1.ExpectedSwitch{
				NvosInterfaces: []*corev1.ExpectedNvosInterface{{MacAddress: "02:00:00:00:00:01"}},
			},
			wantInterfaces: APINvosInterfaces{{
				MacAddress: "02:00:00:00:00:01",
				IsPrimary:  true,
			}},
		},
		{
			desc: "multiple Core interfaces do not inherit the top-level address",
			coreObj: &corev1.ExpectedSwitch{
				NvosInterfaces: []*corev1.ExpectedNvosInterface{
					{MacAddress: "02:00:00:00:00:01"},
					{MacAddress: "02:00:00:00:00:02"},
				},
				NvosIpAddress: cutil.GetPtr("192.0.2.20"),
			},
			wantInterfaces: APINvosInterfaces{
				{
					MacAddress: "02:00:00:00:00:01",
					IsPrimary:  true,
				},
				{MacAddress: "02:00:00:00:00:02"},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			if tc.coreObj != nil {
				tc.dbObj = &cdbm.ExpectedSwitch{}
				tc.dbObj.FromProto(tc.coreObj)
			}
			got := NewAPIExpectedSwitch(tc.dbObj)

			// Verify all fields are properly mapped
			assert.Equal(t, tc.dbObj.BmcMacAddress, got.BmcMacAddress)
			assert.Equal(t, tc.dbObj.SwitchSerialNumber, got.SwitchSerialNumber)
			assert.Equal(t, tc.dbObj.BmcIpAddress, got.BmcIpAddress)
			assert.Equal(t, tc.wantInterfaces, got.NvosInterfaces)
			assert.Equal(t, APINvosMacAddresses(tc.dbObj.NvosMacAddresses), got.NvosMacAddresses)
			encoded, err := json.Marshal(got.NvosInterfaces)
			require.NoError(t, err)
			if tc.wantInterfaces.IPAddress() == nil {
				assert.Contains(t, string(encoded), `"ipAddress":null`)
			} else {
				assert.Contains(t, string(encoded), `"ipAddress":"2001:db8::20"`)
			}
			assert.Equal(t, APILabels(tc.dbObj.Labels), got.Labels)
			assert.Equal(t, tc.dbObj.Created, got.Created)
			assert.Equal(t, tc.dbObj.Updated, got.Updated)
		})
	}
}

func TestNewAPIExpectedSwitchWithNilFields(t *testing.T) {
	dbES := &cdbm.ExpectedSwitch{
		BmcMacAddress:      "00:11:22:33:44:55",
		SwitchSerialNumber: "SWITCH123",
		Labels:             nil,
		Created:            time.Now(),
		Updated:            time.Now(),
	}

	got := NewAPIExpectedSwitch(dbES)

	// Verify fields are properly handled when empty or nil
	assert.Equal(t, dbES.BmcMacAddress, got.BmcMacAddress)
	assert.Equal(t, dbES.SwitchSerialNumber, got.SwitchSerialNumber)
	assert.Nil(t, got.Labels)
	assert.Empty(t, got.NvosInterfaces)
	assert.NotNil(t, got.NvosInterfaces)
	assert.Empty(t, got.NvosMacAddresses)
	assert.NotNil(t, got.NvosMacAddresses)
	encoded, err := json.Marshal(got)
	require.NoError(t, err)
	assert.Contains(t, string(encoded), `"nvosInterfaces":[]`)
	assert.Contains(t, string(encoded), `"nvosMacAddresses":[]`)
}

func TestAPIExpectedSwitchUpdateRequest_Validate(t *testing.T) {
	emptyString := ""
	validSwitchSerial := "SWITCH123"
	validUsername := "admin"
	validPassword := "password123"

	tests := []struct {
		desc          string
		obj           APIExpectedSwitchUpdateRequest
		expectErr     bool
		expectedError string
	}{
		{
			desc: "SwitchSerialNumber with 32 multibyte characters",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: cutil.GetPtr(strings.Repeat("é", 32)),
			},
		},
		{
			desc: "SwitchSerialNumber with 33 multibyte characters",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: cutil.GetPtr(strings.Repeat("é", 33)),
			},
			expectErr:     true,
			expectedError: "switchSerialNumber: Switch Serial Number must be 1-32 characters.",
		},
		{
			desc:      "empty NVOS pair",
			obj:       APIExpectedSwitchUpdateRequest{NvOsUsername: cutil.GetPtr(""), NvOsPassword: cutil.GetPtr("")},
			expectErr: true,
		},
		{
			desc:      "valid NVOS pair without BMC update",
			obj:       APIExpectedSwitchUpdateRequest{NvOsUsername: cutil.GetPtr("admin"), NvOsPassword: cutil.GetPtr("secret")},
			expectErr: false,
		},
		{
			desc: "ok when all fields are provided",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				Labels:             map[string]string{"env": "production", "zone": "us-east-1"},
			},
			expectErr: false,
		},
		{
			desc: "ok when only switch serial and labels are provided",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				Labels:             map[string]string{"team": "devops"},
			},
			expectErr: false,
		},
		{
			desc: "ok when only labels are provided",
			obj: APIExpectedSwitchUpdateRequest{
				Labels: map[string]string{"team": "devops"},
			},
			expectErr: false,
		},
		{
			desc: "ok with nil values for all optional fields",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: nil,
				Labels:             nil,
			},
			expectErr: false,
		},
		{
			desc: "error when switch serial number is empty string",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &emptyString,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: true,
		},
		{
			desc: "ok with valid BMC credentials",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: false,
		},
		{
			desc: "error when BMC username is empty string",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcUsername: &emptyString,
				DefaultBmcPassword: &validPassword,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: true,
		},
		{
			desc: "error when BMC password is empty string",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcPassword: &emptyString,
				DefaultBmcUsername: &validUsername,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: true,
		},
		{
			desc: "ok when BMC username exceeds 255 characters",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcUsername: cutil.GetPtr(strings.Repeat("a", 256)),
				DefaultBmcPassword: &validPassword,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: false,
		},
		// Boundary tests for BMC password (max 255 characters)
		{
			desc: "ok when BMC password is exactly 255 characters",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("a", 255)),
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: false,
		},
		{
			desc: "error when BMC password is 256 characters (over limit)",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("a", 256)),
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: true,
		},
		{
			desc: "ok when BMC password is 128 multibyte characters",
			obj: APIExpectedSwitchUpdateRequest{
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 128)),
			},
			expectErr: false,
		},
		{
			desc: "ok when BMC password is 255 multibyte characters",
			obj: APIExpectedSwitchUpdateRequest{
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 255)),
			},
			expectErr: false,
		},
		{
			desc: "error when BMC password is 256 multibyte characters",
			obj: APIExpectedSwitchUpdateRequest{
				DefaultBmcPassword: cutil.GetPtr(strings.Repeat("é", 256)),
			},
			expectErr: true,
		},
		// Boundary tests for switch serial number (max 32 characters)
		{
			desc: "ok when switch serial number is exactly 32 characters",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: cutil.GetPtr(strings.Repeat("a", 32)),
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: false,
		},
		{
			desc: "error when switch serial number is 33 characters (over limit)",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: cutil.GetPtr(strings.Repeat("a", 33)),
				DefaultBmcUsername: &validUsername,
				DefaultBmcPassword: &validPassword,
				Labels:             map[string]string{"env": "test"},
			},
			expectErr: true,
		},
		// BmcIpAddress validation tests
		{
			desc: "error when BmcIpAddress is limited broadcast",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("255.255.255.255"),
			},
			expectErr: true,
		},
		{
			desc: "valid IPv4 BmcIpAddress",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("192.168.1.10"),
			},
			expectErr: false,
		},
		{
			desc: "valid IPv6 BmcIpAddress",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("2001:db8::1"),
			},
			expectErr: false,
		},
		{
			desc: "invalid BmcIpAddress",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       cutil.GetPtr("not-an-ip"),
			},
			expectErr: true,
		},
		{
			desc: "empty BmcIpAddress (pointer set, value empty)",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       &emptyString,
			},
			expectErr: false,
		},
		{
			desc: "nil BmcIpAddress (default)",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				BmcIpAddress:       nil,
			},
			expectErr: false,
		},
		// NvosInterfaces validation tests
		{
			desc: "ok when NvosInterfaces entries are valid MACs",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00:11:22:33:44:77"}},
			},
			expectErr: false,
		},
		{
			desc: "error when NvosInterfaces entry is not a MAC",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "not-a-mac"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces entry MAC is empty",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: ""}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces is an explicit empty list",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{},
			},
			expectErr: true,
		},
		{
			desc: "ok when deprecated NvosMacAddresses is provided",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosMacAddresses:   json.RawMessage(`["invalid", "invalid"]`),
			},
			expectErr: false,
		},
		{
			desc: "structured NVOS field is accepted alongside ignored legacy data",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}},
				NvosMacAddresses:   json.RawMessage(`{"ignored":true}`),
			},
			expectErr: false,
		},
		{
			desc: "error when NvosInterfaces has duplicate MACs",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00:11:22:33:44:66"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces MACs duplicate across separator styles",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66"}, {MacAddress: "00-11-22-33-44-66"}},
			},
			expectErr: true,
		},
		{
			desc: "error when NvosInterfaces entry MAC is not in the published 6-octet format",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "0011.2233.4455"}},
			},
			expectErr: true,
		},
		{
			desc: "error when more than one NvosInterfaces entry is marked primary",
			obj: APIExpectedSwitchUpdateRequest{
				SwitchSerialNumber: &validSwitchSerial,
				NvosInterfaces:     APINvosInterfaces{{MacAddress: "00:11:22:33:44:66", IsPrimary: true}, {MacAddress: "00:11:22:33:44:77", IsPrimary: true}},
			},
			expectErr: true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			if tc.expectedError != "" {
				assert.EqualError(t, err, tc.expectedError)
			}
			assert.Equal(t, tc.expectErr, err != nil)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestNewAPIExpectedSwitchEdgeCases(t *testing.T) {
	t.Run("with empty strings in fields", func(t *testing.T) {
		dbES := &cdbm.ExpectedSwitch{
			BmcMacAddress:      "",
			SwitchSerialNumber: "",
			Labels:             map[string]string{"": ""},
			Created:            time.Now(),
			Updated:            time.Now(),
		}

		got := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, got)
		assert.Equal(t, "", got.BmcMacAddress)
		assert.Equal(t, "", got.SwitchSerialNumber)
	})

	t.Run("with special characters in labels", func(t *testing.T) {
		dbES := &cdbm.ExpectedSwitch{
			BmcMacAddress:      "00:11:22:33:44:55",
			SwitchSerialNumber: "SWITCH-123",
			Labels: map[string]string{
				"app.kubernetes.io/name":    "cloud-api",
				"app.kubernetes.io/version": "v1.2.3",
				"special-chars":             "value!@#$%^&*()",
			},
			Created: time.Now(),
			Updated: time.Now(),
		}

		got := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, got)
		assert.Equal(t, APILabels(dbES.Labels), got.Labels)
		assert.Equal(t, "cloud-api", got.Labels["app.kubernetes.io/name"])
	})

	t.Run("with unicode characters in labels", func(t *testing.T) {
		dbES := &cdbm.ExpectedSwitch{
			BmcMacAddress:      "00:11:22:33:44:55",
			SwitchSerialNumber: "SWITCH123",
			Labels: map[string]string{
				"location": "東京",
				"owner":    "José García",
				"emoji":    "🚀🔥",
			},
			Created: time.Now(),
			Updated: time.Now(),
		}

		got := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, got)
		assert.Equal(t, "東京", got.Labels["location"])
		assert.Equal(t, "José García", got.Labels["owner"])
		assert.Equal(t, "🚀🔥", got.Labels["emoji"])
	})

	t.Run("with zero time values", func(t *testing.T) {
		dbES := &cdbm.ExpectedSwitch{
			BmcMacAddress:      "00:11:22:33:44:55",
			SwitchSerialNumber: "SWITCH123",
			Created:            time.Time{},
			Updated:            time.Time{},
		}

		got := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, got)
		assert.True(t, got.Created.IsZero())
		assert.True(t, got.Updated.IsZero())
	})
}

func TestNewAPIExpectedSwitchWithSite(t *testing.T) {
	siteID := uuid.New()
	esID := uuid.New()

	t.Run("maps Site summary without registration credentials", func(t *testing.T) {
		site := &cdbm.Site{
			ID:                          siteID,
			Name:                        "Test Site",
			InfrastructureProviderID:    uuid.New(),
			IsSerialConsoleEnabled:      false,
			Status:                      cdbm.SiteStatusRegistered,
			RegistrationToken:           cutil.GetPtr("test-registration-token"),
			RegistrationTokenExpiration: cutil.GetPtr(time.Now()),
			Created:                     time.Now(),
			Updated:                     time.Now(),
		}

		dbES := &cdbm.ExpectedSwitch{
			ID:                 esID,
			SiteID:             siteID,
			BmcMacAddress:      "00:11:22:33:44:55",
			SwitchSerialNumber: "SWITCH123",
			Labels:             map[string]string{},
			Site:               site,
			Created:            time.Now(),
			Updated:            time.Now(),
		}

		apiES := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, apiES)
		require.NotNil(t, apiES.Site)
		assert.Equal(t, siteID.String(), apiES.Site.ID)
		assert.Equal(t, "Test Site", apiES.Site.Name)
		assert.Equal(t, site.InfrastructureProviderID.String(), apiES.Site.InfrastructureProviderID)

		raw, err := json.Marshal(apiES)
		require.NoError(t, err)
		var response struct {
			Site map[string]json.RawMessage `json:"site"`
		}
		require.NoError(t, json.Unmarshal(raw, &response))
		require.Contains(t, response.Site, "id")
		assert.NotContains(t, response.Site, "registrationToken")
		assert.NotContains(t, response.Site, "registrationTokenExpiration")
	})

	t.Run("handles nil Site gracefully", func(t *testing.T) {
		dbES := &cdbm.ExpectedSwitch{
			ID:                 esID,
			SiteID:             siteID,
			BmcMacAddress:      "00:11:22:33:44:55",
			SwitchSerialNumber: "SWITCH123",
			Labels:             map[string]string{},
			Site:               nil,
			Created:            time.Now(),
			Updated:            time.Now(),
		}

		apiES := NewAPIExpectedSwitch(dbES)
		assert.NotNil(t, apiES)
		assert.Nil(t, apiES.Site)
	})
}

func TestAPIExpectedSwitchUpdateRequest_ToProto(t *testing.T) {
	tests := []struct {
		name      string
		body      string
		wantPaths []string
	}{
		{name: "omitted fields preserve Core state", body: `{}`},
		{name: "null fields preserve Core state", body: `{"defaultBmcUsername":null,"defaultBmcPassword":null,"nvOsUsername":null,"nvOsPassword":null,"labels":null}`},
		{name: "explicit zero and empty values remain selected", body: `{"slotId":0,"labels":{}}`, wantPaths: []string{"metadata.labels"}},
		{name: "slot ID alone selects derived labels", body: `{"slotId":0}`, wantPaths: []string{"metadata.labels"}},
		{name: "BMC username leaves the password unselected", body: `{"defaultBmcUsername":"admin","defaultBmcPassword":null}`, wantPaths: []string{"bmc_username"}},
		{name: "BMC password leaves the username unselected", body: `{"defaultBmcPassword":"secret"}`, wantPaths: []string{"bmc_password"}},
		{name: "BMC pair is selected together", body: `{"defaultBmcUsername":"admin","defaultBmcPassword":"secret"}`, wantPaths: []string{"bmc_username", "bmc_password"}},
		{name: "NVOS username leaves the password unselected", body: `{"nvOsUsername":"admin","nvOsPassword":null}`, wantPaths: []string{"nvos_username"}},
		{name: "NVOS password leaves the username unselected", body: `{"nvOsPassword":"secret"}`, wantPaths: []string{"nvos_password"}},
		{name: "NVOS pair leaves BMC unchanged", body: `{"nvOsUsername":"admin","nvOsPassword":"secret"}`, wantPaths: []string{"nvos_username", "nvos_password"}},
		{
			name:      "nvos interface replacement selects ports and address",
			body:      `{"nvosInterfaces":[{"macAddress":"00:11:22:33:44:66","isPrimary":true}]}`,
			wantPaths: []string{"nvos_interfaces", "nvos_ip_address"},
		},
		{name: "deprecated empty MAC list is ignored", body: `{"nvosMacAddresses":[]}`},
		{name: "deprecated nonempty MAC list is ignored", body: `{"nvosMacAddresses":["00:11:22:33:44:66"]}`},
		{name: "deprecated arbitrary JSON is ignored", body: `{"nvosMacAddresses":{"ignored":true}}`},
		{
			name:      "structured field wins over legacy content",
			body:      `{"nvosMacAddresses":["invalid"],"nvosInterfaces":[{"macAddress":"00:11:22:33:44:66","isPrimary":true}]}`,
			wantPaths: []string{"nvos_interfaces", "nvos_ip_address"},
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var request APIExpectedSwitchUpdateRequest
			require.NoError(t, json.Unmarshal([]byte(test.body), &request))
			require.NoError(t, request.Validate())
			patch := request.ToProto(&cdbm.ExpectedSwitch{SlotID: cutil.GetPtr(int32(0))})
			encoded, err := protojson.Marshal(patch)
			require.NoError(t, err)
			var decoded corev1.PatchExpectedSwitchRequest
			require.NoError(t, protojson.Unmarshal(encoded, &decoded))
			require.NotNil(t, decoded.UpdateMask)
			assert.ElementsMatch(t, test.wantPaths, decoded.GetUpdateMask().GetPaths())
			if request.SlotID != nil {
				labels := decoded.GetExpectedSwitch().GetMetadata().GetLabels()
				require.Len(t, labels, 1)
				assert.Equal(t, "slot_id", labels[0].GetKey())
				assert.Equal(t, "0", labels[0].GetValue())
			}
			if request.DefaultBmcUsername != nil {
				assert.Equal(t, *request.DefaultBmcUsername, decoded.GetExpectedSwitch().GetBmcUsername())
			}
			if request.DefaultBmcPassword != nil {
				assert.Equal(t, *request.DefaultBmcPassword, decoded.GetExpectedSwitch().GetBmcPassword())
			}
			assert.Equal(t, request.NvOsUsername, decoded.GetExpectedSwitch().NvosUsername)
			assert.Equal(t, request.NvOsPassword, decoded.GetExpectedSwitch().NvosPassword)
		})
	}
}
