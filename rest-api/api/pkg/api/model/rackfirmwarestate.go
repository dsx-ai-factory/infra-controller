// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// APIRackFirmwareState keeps firmware evidence on each inventory member, with
// collection coverage and shared tasks for the whole rack.
type APIRackFirmwareState struct {
	// ID is the external inventory rack ID, or nil when the service omits it.
	ID *string `json:"id"`
	// Actual counts the availability of installed firmware collections.
	Actual APIRackFirmwareCoverage `json:"actual"`
	// Desired independently counts the availability of expected firmware collections.
	Desired APIRackFirmwareCoverage `json:"desired"`
	// Operations contains each outstanding firmware task once.
	Operations APIRackFirmwareOperations `json:"operations"`
	// Components includes every current inventory member, including unlinked and unsupported types.
	Components []APIRackComponentFirmwareState `json:"components"`
}

// APIRackFirmwareCoverage preserves Flow's collection counts without inferring
// update completion or whether installed versions match their expectations.
type APIRackFirmwareCoverage struct {
	// Total counts every current inventory member.
	Total uint64 `json:"total"`
	// Reporting counts received collections, including empty collections and failed entries.
	Reporting uint64 `json:"reporting"`
	// Unsupported counts inventory kinds or backend reads without firmware support.
	Unsupported uint64 `json:"unsupported"`
	// Unavailable counts other missing collections, including unlinked members and failed reads.
	Unavailable uint64 `json:"unavailable"`
}

// APIRackFirmwareOperations holds full task records shared by component references.
type APIRackFirmwareOperations struct {
	// Tasks preserves creation-time then UUID order, including selections no longer in current inventory.
	Tasks []APIFirmwareTask `json:"tasks"`
	// TasksError explains an unavailable list, not a failed firmware operation.
	TasksError *APIFirmwareReadError `json:"tasksError"`
}

// APIRackComponentType names an inventory kind, including kinds without firmware support.
type APIRackComponentType string

// APIRackComponentFirmwareState preserves independently available firmware
// sections for one current inventory member.
type APIRackComponentFirmwareState struct {
	// ID is the stored external component ID, or nil when absent. A stored
	// link can still be invalid or unavailable to Core.
	ID *string `json:"id"`
	// Type retains known unsupported types; unrecognized service types use `Unknown`.
	Type APIRackComponentType `json:"type"`
	// Actual is this member's live installed firmware or read error.
	Actual APIFirmwareObservation `json:"actual"`
	// Desired is this member's effective expected firmware or read error.
	Desired APIExpectedFirmware `json:"desired"`
	// Operations contains this member's actions and references to shared rack tasks.
	Operations APIRackComponentFirmwareOperations `json:"operations"`
}

// APIRackComponentFirmwareOperations keeps actions local to their component
// while referring to full task records in the enclosing rack response.
type APIRackComponentFirmwareOperations struct {
	// Actions lists current work, requests, jobs, then unresolved references.
	Actions []APIFirmwareAction `json:"actions"`
	// ActionsError identifies independent action reads that were unavailable.
	ActionsError *APIFirmwareActionReadErrors `json:"actionsError"`
	// Tasks contains this member's recorded selections in root task order.
	Tasks []APIFirmwareTaskReference `json:"tasks"`
	// TasksError is nil for successful references, `Unsupported` for absent
	// service data, or the read error mirrored from the rack task list.
	TasksError *APIFirmwareReadError `json:"tasksError"`
}

// APIFirmwareTaskReference identifies a root task that selected this member.
// Firmware tasks on a shelf do not imply selection of other rack members.
type APIFirmwareTaskReference struct {
	// ID is the public task UUID matching a full record in the rack's operations.
	ID string `json:"id"`
}

// FromProto preserves Flow's coverage and inventory order without substituting
// internal UUIDs for external identities or synthesizing a rack firmware version.
func (d *APIRackFirmwareState) FromProto(p *flowv1.RackFirmwareDetails) {
	*d = APIRackFirmwareState{Components: []APIRackComponentFirmwareState{}}
	if p.GetRackExternalId() != "" {
		d.ID = cutil.GetPtr(p.GetRackExternalId())
	}
	d.Actual.FromProto(p.GetActual())
	d.Desired.FromProto(p.GetDesired())
	d.Operations.FromProto(p.GetOperations())
	for _, member := range p.GetComponents() {
		component := APIRackComponentFirmwareState{}
		component.FromProto(member)
		d.Components = append(d.Components, component)
	}
}

// FromProto copies collection availability; a missing summary leaves zero counts.
func (d *APIRackFirmwareCoverage) FromProto(p *flowv1.RackFirmwareCoverage) {
	*d = APIRackFirmwareCoverage{
		Total: p.GetTotal(), Reporting: p.GetReporting(),
		Unsupported: p.GetUnsupported(), Unavailable: p.GetUnavailable(),
	}
}

// FromProto uses the same task conversion as the tray response. Actions remain
// on components and are not duplicated in the rack's operations.
func (d *APIRackFirmwareOperations) FromProto(p *flowv1.RackFirmwareOperations) {
	tasks := APIFirmwareOperations{}
	tasks.tasksFromProto(p.GetTasks())
	*d = APIRackFirmwareOperations{Tasks: tasks.Tasks, TasksError: tasks.TasksError}
}

// FromProto retains known inventory kinds and uses `Unknown` for future service values.
func (k *APIRackComponentType) FromProto(p flowv1.ComponentType) {
	*k = APIRackComponentType(enumOr(ProtoToAPIRackComponentTypeName, p, "Unknown"))
}

// FromProto keeps installed firmware, expectations and operations independent.
func (d *APIRackComponentFirmwareState) FromProto(p *flowv1.RackComponentFirmwareDetails) {
	*d = APIRackComponentFirmwareState{}
	d.Type.FromProto(p.GetComponentType())
	if p != nil {
		d.ID = p.ComponentId
	}
	d.Actual.FromProto(p.GetActual())
	d.Desired.FromProto(p.GetDesired())
	d.Operations.FromProto(p.GetOperations())
}

// FromProto preserves available actions beside failed task reads. Missing task
// references stay distinguishable from a successful empty selection.
func (d *APIRackComponentFirmwareOperations) FromProto(p *flowv1.RackComponentFirmwareOperations) {
	actions := APIFirmwareOperations{}
	actions.actionsFromProto(p.GetActions())
	*d = APIRackComponentFirmwareOperations{
		Actions: actions.Actions, ActionsError: actions.ActionsError,
		Tasks: []APIFirmwareTaskReference{}, TasksError: cutil.GetPtr[APIFirmwareReadError]("Unsupported"),
	}
	references := p.GetTasks()
	if references == nil {
		return
	}
	d.TasksError = nil
	if references.Error != nil {
		d.TasksError = new(APIFirmwareReadError)
		d.TasksError.FromProto(*references.Error)
		return
	}
	for _, id := range references.Ids {
		d.Tasks = append(d.Tasks, APIFirmwareTaskReference{ID: id.GetId()})
	}
}
