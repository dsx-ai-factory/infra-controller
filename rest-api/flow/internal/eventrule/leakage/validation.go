// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package leakage

import (
	"fmt"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
)

// ValidateAction checks leakage-specific requirements on a structurally valid
// action. Severity conditions may be omitted or select critical severity only.
func ValidateAction(action eventrule.Action) error {
	for i, severity := range action.Condition.Severities {
		if severity != eventrule.SeverityCritical {
			return fmt.Errorf("condition.severities[%d]: severity %q cannot match event type %q; expected %q", i, severity, TypeHardwareLeakDetected, eventrule.SeverityCritical)
		}
	}
	return nil
}
