// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"fmt"
	"time"
)

// ValidateTimeWindow allows both boundaries to be omitted or requires both to
// be supplied, with start preceding end. It compares full-precision instants;
// callers apply timestamp range rules. Unix epoch zero is a valid instant.
func ValidateTimeWindow(start, end *time.Time) error {
	if (start == nil) != (end == nil) {
		return fmt.Errorf("start time and end time must be supplied together")
	}
	if start != nil && end != nil && !start.Before(*end) {
		return fmt.Errorf("start time must be before end time")
	}

	return nil
}

// ValidateUnixSecondTimeWindow validates a window at whole Unix-second precision,
// with zero reserved for omission. Both boundaries must be omitted or supplied
// together. Supplied boundaries must not convert to Unix second zero. Input
// timestamps are unchanged.
func ValidateUnixSecondTimeWindow(start, end *time.Time) error {
	var boundaries [2]*time.Time
	for i, boundary := range []struct {
		name  string
		value *time.Time
	}{
		{name: "start", value: start},
		{name: "end", value: end},
	} {
		if boundary.value == nil {
			continue
		}

		seconds := boundary.value.Unix()
		if seconds == 0 {
			return fmt.Errorf("%s time: timestamp cannot convert to Unix second zero because zero represents omission", boundary.name)
		}

		normalized := time.Unix(seconds, 0)
		boundaries[i] = &normalized
	}

	return ValidateTimeWindow(boundaries[0], boundaries[1])
}
