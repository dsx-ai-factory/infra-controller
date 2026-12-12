// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package dps

import (
	"crypto/sha256"
	"encoding/binary"
	"fmt"
	"strings"

	"github.com/google/uuid"
)

// ExternalIDForVPCGroup derives a stable positive int64 DPS external_id from a
// VPC UUID and the name of its resource group. DPS keeps external IDs unique,
// so including the name lets a VPC's replacement group coexist with the group
// it replaces. The derivation must stay stable across releases, because a
// retried VPC create recognizes its earlier group by this value.
func ExternalIDForVPCGroup(vpcID, resourceGroup string) (int64, error) {
	id, err := uuid.Parse(strings.TrimSpace(vpcID))
	if err != nil {
		return 0, fmt.Errorf("parse VPC ID %q: %w", vpcID, err)
	}

	// The UUID has a fixed length, so appending the name is unambiguous.
	digest := sha256.Sum256(append(id[:], strings.TrimSpace(resourceGroup)...))
	externalID := int64(binary.BigEndian.Uint64(digest[:8]) & (1<<63 - 1))
	if externalID == 0 {
		externalID = 1
	}
	return externalID, nil
}
