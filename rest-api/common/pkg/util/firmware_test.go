// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package util

import (
	"testing"

	"github.com/stretchr/testify/assert"
)

// TestIsDisplayableFirmwareValue keeps the shared display policy independent of
// manifest parsing. Unsafe locations must not become public version or ID text.
func TestIsDisplayableFirmwareValue(t *testing.T) {
	for _, tc := range []struct {
		name, value string
		want        bool
	}{
		// Display inspection accepts opaque bytes without URL-decoding them.
		{name: "opaque ID", value: " vendor-%2F-image ", want: true},
		// Whitespace-only metadata is not an absent configured-default request.
		{name: "whitespace", value: " \t ", want: true},
		// One quoted scalar is inspected without rewriting the caller's value.
		{name: "quoted version", value: `"2.0.0"`, want: true},
		// Empty IDs are absent even though whitespace-only stored input is retained.
		{name: "empty"},
		// Locations can omit both a scheme and a host separator.
		{name: "network path", value: "//artifact/private-target-data"},
		{name: "signed location", value: "artifact?token=private-target-data"},
		// A scheme is unsafe even without path delimiters.
		{name: "scheme", value: "mailto:private-target-data"},
		// Isolate URL parse failure from the earlier delimiter rejection.
		{name: "malformed percent escape", value: "image%zz"},
		// Invisible format/control bytes cannot disguise private structured text.
		{name: "format character", value: "\ufeffopaque"},
		{name: "control character", value: "opaque\x00"},
		// Unquoting does not authorize nested input or a malformed scalar.
		{name: "quoted payload", value: `"{\"auth\":\"private\"}"`},
		{name: "malformed quote", value: `"unfinished`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			assert.Equal(t, tc.want, IsDisplayableFirmwareValue(tc.value))
		})
	}
}

// TestIsDisplayableFirmwareObjectID keeps malformed legacy action IDs absent,
// while valid quoted Unicode and version metadata retain their existing meaning.
func TestIsDisplayableFirmwareObjectID(t *testing.T) {
	for _, tc := range []struct {
		name, value string
		want        bool
	}{
		// A high surrogate needs an immediately following low surrogate.
		{name: "unpaired high surrogate", value: `"fw-\ud800"`},
		// A low surrogate cannot stand alone or follow ordinary text.
		{name: "unpaired low surrogate", value: `"fw-\udc00"`},
		// An ordinary escape does not complete a preceding high surrogate.
		{name: "wrong second escape", value: `"fw-\ud800\u0041"`},
		// Valid pairs remain valid opaque IDs, including upper-case hex digits.
		{name: "paired surrogates", value: `"fw-\uD83D\uDE80"`, want: true},
		// A literal replacement character is valid, unlike an unpaired escape.
		{name: "replacement character", value: `"fw-\ufffd"`, want: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			assert.Equal(t, tc.want, IsDisplayableFirmwareObjectID(tc.value))
			assert.True(t, IsDisplayableFirmwareValue(tc.value), "version metadata policy remains unchanged")
		})
	}
}
