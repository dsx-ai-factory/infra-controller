// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package leakage

import (
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/stretchr/testify/require"
)

func TestValidateAction(t *testing.T) {
	for _, test := range []struct {
		name    string
		action  eventrule.Action
		wantErr string
	}{
		{name: "no severity condition", action: eventrule.Action{Spec: &eventrule.Noop{}}},
		{name: "critical condition", action: eventrule.Action{Condition: eventrule.ActionCondition{Severities: []eventrule.Severity{eventrule.SeverityCritical}}, Spec: &eventrule.Noop{}}},
		{name: "unsupported condition", action: eventrule.Action{Condition: eventrule.ActionCondition{Severities: []eventrule.Severity{eventrule.SeverityInfo}}, Spec: &eventrule.Noop{}}, wantErr: `condition.severities[0]: severity "info" cannot match event type "hardware.leak.detected"; expected "critical"`},
		{name: "mixed conditions report unsupported severity and index", action: eventrule.Action{Condition: eventrule.ActionCondition{Severities: []eventrule.Severity{eventrule.SeverityCritical, eventrule.SeverityWarning}}, Spec: &eventrule.Noop{}}, wantErr: `condition.severities[1]: severity "warning" cannot match event type "hardware.leak.detected"; expected "critical"`},
		{name: "alert severity is independent", action: eventrule.Action{Spec: &eventrule.SendAlert{Severity: eventrule.SeverityWarning}}},
	} {
		t.Run(test.name, func(t *testing.T) {
			test.action.Name = "record"
			require.NoError(t, test.action.Validate())
			err := ValidateAction(test.action)
			if test.wantErr != "" {
				require.EqualError(t, err, test.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}
