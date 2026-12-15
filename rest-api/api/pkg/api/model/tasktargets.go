// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"

// taskTargetGroup holds validated external identities before conversion to a
// power or firmware response. Its fields match those public target-group models.
type taskTargetGroup struct {
	Type         string
	ComponentIDs []string
}

// taskTargetGroupsFromProto matches external identities against the complete
// recorded selection in service order. Failure returns no partial groups, so a
// task cannot appear to target fewer components or fall back to internal UUIDs.
func taskTargetGroupsFromProto(recorded *flowv1.ComponentsByType, external []*flowv1.ExternalRef) ([]taskTargetGroup, bool) {
	groups := []taskTargetGroup{}
	nextTarget := 0
	for _, group := range recorded.GetGroups() {
		if len(group.GetComponentIds()) == 0 {
			continue
		}
		componentType, known := ProtoToAPIRackComponentTypeName[group.GetType()]
		if !known || group.GetType() == flowv1.ComponentType_COMPONENT_TYPE_UNKNOWN {
			return nil, false
		}
		entry := taskTargetGroup{Type: componentType, ComponentIDs: []string{}}
		for range group.GetComponentIds() {
			if nextTarget >= len(external) {
				return nil, false
			}
			target := external[nextTarget]
			if target.GetType() != group.GetType() || target.GetId() == "" {
				return nil, false
			}
			entry.ComponentIDs = append(entry.ComponentIDs, target.GetId())
			nextTarget++
		}
		groups = append(groups, entry)
	}
	if nextTarget != len(external) {
		return nil, false
	}
	return groups, true
}
