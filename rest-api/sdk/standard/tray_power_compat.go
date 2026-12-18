// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

// UpdatePowerStateRequest sets a tray power request using the shared power fields.
//
// Deprecated: Use UpdateTrayPowerStateRequest to set a tray power request.
func (r ApiPowerControlTrayRequest) UpdatePowerStateRequest(request UpdatePowerStateRequest) ApiPowerControlTrayRequest {
	return r.UpdateTrayPowerStateRequest(UpdateTrayPowerStateRequest{
		ExecutionMode:          request.ExecutionMode,
		SiteId:                 request.SiteId,
		State:                  request.State,
		RuleId:                 request.RuleId,
		OverrideReadinessCheck: request.OverrideReadinessCheck,
	})
}
