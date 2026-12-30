// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package operations

import (
	"testing"

	"github.com/stretchr/testify/require"
)

func TestValidateForSubmission(t *testing.T) {
	for _, test := range []struct {
		name      string
		operation Operation
		wantErr   string
	}{
		{name: "operation without additional requirements", operation: &PowerControlTaskInfo{Operation: PowerOperationForcePowerOff}},
		{name: "structural validation", operation: &PowerControlTaskInfo{}, wantErr: "invalid power control operation"},
		{name: "valid firmware submission", operation: &FirmwareControlTaskInfo{Operation: FirmwareOperationUpgrade, StartTime: 123, EndTime: 456}},
		{name: "firmware window validation", operation: &FirmwareControlTaskInfo{Operation: FirmwareOperationUpgrade, StartTime: 123}, wantErr: "firmware control: start time and end time must be supplied together"},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := ValidateForSubmission(test.operation)
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestFirmwareControlTaskInfo_validateTimeWindow(t *testing.T) {
	for _, test := range []struct {
		name       string
		start, end int64
		wantErr    string
	}{
		{name: "omitted window"},
		{name: "complete window", start: 123, end: 456},
		{name: "start only", start: 123, wantErr: "start time and end time must be supplied together"},
		{name: "end only", end: 456, wantErr: "start time and end time must be supplied together"},
		{name: "reversed window", start: 456, end: 123, wantErr: "start time must be before end time"},
	} {
		t.Run(test.name, func(t *testing.T) {
			operation := &FirmwareControlTaskInfo{StartTime: test.start, EndTime: test.end}
			err := operation.validateTimeWindow()
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}
