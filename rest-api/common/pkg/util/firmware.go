// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package util

import (
	"encoding/json"
	"net/url"
	"strconv"
	"strings"
	"unicode"
)

// IsDisplayableFirmwareValue reports whether a nonempty firmware version or
// object ID can be displayed unchanged. It rejects structured input, locations,
// URI syntax and format/control characters. Inspection trims and unquotes once;
// callers retain the original string. This governs display, not backend admission.
func IsDisplayableFirmwareValue(value string) bool {
	if value == "" {
		return false
	}
	inspected := strings.TrimSpace(value)
	if strings.HasPrefix(inspected, `"`) {
		var scalar string
		err := json.Unmarshal([]byte(inspected), &scalar)
		if err != nil {
			return false
		}
		inspected = strings.TrimSpace(scalar)
	}
	// Check the whole value: a BOM or other prefix must not disguise inline JSON.
	// Paths, query/userinfo delimiters and fragments can contain artifact secrets.
	if strings.ContainsAny(inspected, "{}[]\"/\\?@&#=") {
		return false
	}
	for _, r := range inspected {
		if unicode.Is(unicode.Cf, r) || (unicode.IsControl(r) && !unicode.IsSpace(r)) {
			return false
		}
	}
	parsed, err := url.Parse(inspected)
	if err != nil {
		return false
	}
	return parsed.Scheme == "" && parsed.Host == ""
}

// IsDisplayableFirmwareObjectID follows Core's action-target contract, including
// withholding malformed quoted Unicode. Flow task metadata (including manifest
// identities) keeps the existing Go JSON behavior in IsDisplayableFirmwareValue.
func IsDisplayableFirmwareObjectID(value string) bool {
	if !IsDisplayableFirmwareValue(value) {
		return false
	}
	remaining := strings.TrimSpace(value)
	if !strings.HasPrefix(remaining, `"`) {
		return true
	}
	// JSON syntax is already valid, and decoded literal backslashes were rejected
	// above. Each remaining \u therefore starts a four-digit Unicode escape.
	// Go substitutes unpaired UTF-16 surrogates; Core requires them to be absent.
	for {
		_, tail, found := strings.Cut(remaining, `\u`)
		if !found {
			return true
		}
		code, _ := strconv.ParseUint(tail[:4], 16, 16)
		remaining = tail[4:]
		switch {
		case code >= 0xd800 && code <= 0xdbff:
			low, paired := strings.CutPrefix(remaining, `\u`)
			if !paired || len(low) < 4 {
				return false
			}
			code, err := strconv.ParseUint(low[:4], 16, 16)
			if err != nil || code < 0xdc00 || code > 0xdfff {
				return false
			}
			remaining = low[4:]
		case code >= 0xdc00 && code <= 0xdfff:
			return false
		}
	}
}
