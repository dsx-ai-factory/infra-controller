// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

type oneOfVariantDecoder interface {
	decodeOneOfVariant(data []byte) error
}

// decodeOneOfVariant enforces required-field and unknown-field checks while
// matching oneOf candidate schemas so lenient response UnmarshalJSON methods do
// not cause multiple object variants to match the same payload.
func decodeOneOfVariant[T any](data []byte, target **T) error {
	var candidate T
	strict, ok := any(&candidate).(oneOfVariantDecoder)
	if ok {
		err := strict.decodeOneOfVariant(data)
		if err != nil {
			*target = nil
			return err
		}
		*target = &candidate
		return nil
	}

	err := newStrictDecoder(data).Decode(target)
	if err != nil {
		*target = nil
		return err
	}
	return nil
}
