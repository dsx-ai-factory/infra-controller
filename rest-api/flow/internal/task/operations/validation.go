// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package operations

import (
	"fmt"
	"time"

	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

// ValidateForSubmission checks a non-nil operation and its submission
// requirements. Historical payloads use Operation.Validate so legacy partial
// firmware windows remain readable.
func ValidateForSubmission(operation Operation) error {
	err := operation.Validate()
	if err != nil {
		return err
	}
	firmware, ok := operation.(*FirmwareControlTaskInfo)
	if ok {
		err = firmware.validateTimeWindow()
		if err != nil {
			return fmt.Errorf("firmware control: %w", err)
		}
	}
	return nil
}

func (t *FirmwareControlTaskInfo) validateTimeWindow() error {
	var start, end *time.Time
	if t.StartTime != 0 {
		start = new(time.Unix(t.StartTime, 0))
	}
	if t.EndTime != 0 {
		end = new(time.Unix(t.EndTime, 0))
	}
	return flowvalidation.ValidateUnixSecondTimeWindow(start, end)
}
