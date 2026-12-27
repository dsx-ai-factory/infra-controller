// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package dps

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestExternalIDForVPCGroup(t *testing.T) {
	const vpcID = "00000000-0000-0002-8000-000000000000"

	tests := []struct {
		name          string
		vpcID         string
		resourceGroup string
		want          int64
		wantError     string
	}{
		{
			// Pinned value: a retried VPC create recognizes its earlier group
			// by this ID, so the derivation must not change between releases.
			name:          "derives a stable ID from the VPC ID and group name",
			vpcID:         vpcID,
			resourceGroup: "group-a",
			want:          5969625383346078010,
		},
		{
			name:          "differs by group name for the same VPC",
			vpcID:         vpcID,
			resourceGroup: "group-b",
			want:          3781179999521800560,
		},
		{
			name:          "differs by VPC ID for the same group name",
			vpcID:         "00000000-0000-0003-8000-000000000000",
			resourceGroup: "group-a",
			want:          1590936258892664080,
		},
		{
			name:          "trims VPC ID and group name whitespace",
			vpcID:         " " + vpcID + " ",
			resourceGroup: " group-a ",
			want:          5969625383346078010,
		},
		{
			name:          "rejects invalid UUID",
			vpcID:         "not-a-uuid",
			resourceGroup: "group-a",
			wantError:     "parse VPC ID",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got, err := ExternalIDForVPCGroup(test.vpcID, test.resourceGroup)
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				return
			}

			require.NoError(t, err)
			assert.Equal(t, test.want, got)
			assert.Positive(t, got)
		})
	}
}
