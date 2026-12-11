// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"bytes"
	"encoding/json"
)

type oneOfVariantDecoder interface {
	decodeOneOfVariant(data []byte, strict bool) error
}

// decodeOneOfVariant enforces required-field checks while matching oneOf
// candidate schemas so lenient response UnmarshalJSON methods do not cause
// multiple object variants to match the same payload. With strict set, unknown
// fields also fail the match. Generated oneOf decoders match strictly first and
// retry without strict only when no variant matched.
func decodeOneOfVariant[T any](data []byte, target **T, strict bool) error {
	var candidate T
	variant, ok := any(&candidate).(oneOfVariantDecoder)
	if ok {
		err := variant.decodeOneOfVariant(data, strict)
		if err != nil {
			*target = nil
			return err
		}
		*target = &candidate
		return nil
	}

	err := newOneOfVariantDecoder(data, strict).Decode(target)
	if err != nil {
		*target = nil
		return err
	}
	return nil
}

// newOneOfVariantDecoder returns a decoder that rejects unknown fields only
// when strict is set.
func newOneOfVariantDecoder(data []byte, strict bool) *json.Decoder {
	if strict {
		return newStrictDecoder(data)
	}
	return json.NewDecoder(bytes.NewReader(data))
}
