// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"testing"
	"time"

	"github.com/stretchr/testify/require"
)

func TestValidateTimeWindow(t *testing.T) {
	start := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	end := start.Add(time.Hour)
	epoch := time.Unix(0, 0)
	subsecond := start.Add(time.Nanosecond)
	sameInstant := start.In(time.FixedZone("offset", 2*60*60))
	for _, tc := range []struct {
		name       string
		start, end *time.Time
		wantErr    string
	}{
		{name: "omitted boundaries"},
		{name: "start only", start: &start, wantErr: "start time and end time must be supplied together"},
		{name: "end only", end: &end, wantErr: "start time and end time must be supplied together"},
		{name: "ordered instants", start: &start, end: &end},
		{name: "Unix epoch is valid", start: &epoch, end: &start},
		{name: "subsecond precision is preserved", start: &start, end: &subsecond},
		{name: "equal instants", start: &start, end: &start, wantErr: "start time must be before end time"},
		{name: "reversed instants", start: &end, end: &start, wantErr: "start time must be before end time"},
		{name: "equal instants with different offsets", start: &start, end: &sameInstant, wantErr: "start time must be before end time"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := ValidateTimeWindow(tc.start, tc.end)
			if tc.wantErr != "" {
				require.EqualError(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestValidateUnixSecondTimeWindow(t *testing.T) {
	start := time.Date(2026, 12, 1, 12, 0, 0, 100_000_000, time.UTC)
	end := start.Add(time.Second)
	crossSecondStart := time.Date(2026, 12, 1, 12, 0, 0, 900_000_000, time.UTC)
	crossSecondEnd := crossSecondStart.Add(200 * time.Millisecond)
	sameSecond := start.Add(time.Nanosecond)
	epoch := time.Unix(0, 0)
	epochFraction := epoch.Add(500 * time.Millisecond)
	beforeEpoch := epoch.Add(-time.Nanosecond)
	for _, tc := range []struct {
		name       string
		start, end *time.Time
		wantErr    string
	}{
		{name: "omitted boundaries"},
		{name: "start only", start: &start, wantErr: "start time and end time must be supplied together"},
		{name: "end only", end: &end, wantErr: "start time and end time must be supplied together"},
		{name: "ordered seconds", start: &start, end: &end},
		{name: "subsecond window crosses Unix second boundary", start: &crossSecondStart, end: &crossSecondEnd},
		{name: "subsecond window collapses", start: &start, end: &sameSecond, wantErr: "start time must be before end time"},
		{name: "reversed seconds", start: &end, end: &start, wantErr: "start time must be before end time"},
		{name: "epoch start", start: &epoch, end: &end, wantErr: "start time: timestamp cannot convert to Unix second zero"},
		{name: "fractional epoch end", start: &beforeEpoch, end: &epochFraction, wantErr: "end time: timestamp cannot convert to Unix second zero"},
		{name: "negative Unix second is valid", start: &beforeEpoch, end: &start},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var originalStart, originalEnd time.Time
			if tc.start != nil {
				originalStart = *tc.start
			}
			if tc.end != nil {
				originalEnd = *tc.end
			}
			err := ValidateUnixSecondTimeWindow(tc.start, tc.end)
			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)
			} else {
				require.NoError(t, err)
			}
			if tc.start != nil {
				require.Equal(t, originalStart, *tc.start)
			}
			if tc.end != nil {
				require.Equal(t, originalEnd, *tc.end)
			}
		})
	}
}
