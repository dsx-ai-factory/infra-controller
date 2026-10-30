// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package codec encodes and decodes versioned event-rule persistence formats.
package codec

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
)

// UnsupportedVersionError identifies persisted data whose format is not supported
// by this Flow binary. Callers can distinguish it from malformed persisted data.
type UnsupportedVersionError struct {
	// Format identifies the independently versioned persistence format.
	Format string
	// Version is the format version found in the stored data.
	Version int
}

func (e *UnsupportedVersionError) Error() string {
	return fmt.Sprintf("unsupported %s version %d", e.Format, e.Version)
}

type versionHeader struct {
	Version int `json:"version"`
}

func decodeVersion(data json.RawMessage, name string) (int, error) {
	var header versionHeader
	if err := json.Unmarshal(data, &header); err != nil {
		return 0, fmt.Errorf("decode %s header: %w", name, err)
	}

	return header.Version, nil
}

func decodeStrict(data json.RawMessage, target any) error {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()

	if err := decoder.Decode(target); err != nil {
		return err
	}

	if err := decoder.Decode(&struct{}{}); err != io.EOF {
		if err == nil {
			return fmt.Errorf("unexpected trailing JSON value")
		}
		return err
	}

	return nil
}
