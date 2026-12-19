// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"

	"github.com/stretchr/testify/assert"
)

// TestAPIMachineBMCResetRequest_ToProto retains the machine target in Core's
// device selector so the proxy can forward the request without interpreting it.
func TestAPIMachineBMCResetRequest_ToProto(t *testing.T) {
	req := APIMachineBMCResetRequest{UseIpmiTool: true}

	protoReq := req.ToProto("machine-1")
	assert.Equal(t, "machine-1", protoReq.GetDeviceId().GetMachineId().GetId())
	assert.True(t, protoReq.GetUseIpmitool())
}
