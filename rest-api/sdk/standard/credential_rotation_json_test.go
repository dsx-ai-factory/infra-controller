// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestCredentialRotationStatus_UnmarshalJSON(t *testing.T) {
	t.Run("accepts null quarantined device MACs from older servers", func(t *testing.T) {
		var rotation CredentialRotationStatus
		require.NoError(t, json.Unmarshal([]byte(`{"targetVersion":1,"converged":0,"pending":0,"quarantined":0,"quarantinedDeviceMacs":null,"started":null,"complete":true}`), &rotation))
		require.Empty(t, rotation.GetQuarantinedDeviceMacs())
	})

	t.Run("accepts missing quarantined device MACs from older servers", func(t *testing.T) {
		var rotation CredentialRotationStatus
		require.NoError(t, json.Unmarshal([]byte(`{"targetVersion":1,"converged":0,"pending":0,"quarantined":0,"started":null,"complete":true}`), &rotation))
		require.Empty(t, rotation.GetQuarantinedDeviceMacs())
	})
}
