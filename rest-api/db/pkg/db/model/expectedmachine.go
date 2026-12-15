// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/google/uuid"
	"go.opentelemetry.io/otel/attribute"
	otrace "go.opentelemetry.io/otel/trace"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"

	"github.com/uptrace/bun"
)

// ExpectedMachineDpuPolicy names how NICo treats a host's DPU hardware.
type ExpectedMachineDpuPolicy string

// Supported ExpectedMachineDpuPolicy values. Inherit uses the site-wide
// dpu_policy, which is how Core treats its default DPU_MODE.
const (
	ExpectedMachineDpuPolicyInherit ExpectedMachineDpuPolicy = "Inherit"
	ExpectedMachineDpuPolicyNic     ExpectedMachineDpuPolicy = "Nic"
	ExpectedMachineDpuPolicyIgnore  ExpectedMachineDpuPolicy = "Ignore"
)

// ToProto maps a validated policy to Core's DpuMode.
func (p ExpectedMachineDpuPolicy) ToProto() corev1.DpuMode {
	switch p {
	case ExpectedMachineDpuPolicyInherit:
		return corev1.DpuMode_DPU_MODE
	case ExpectedMachineDpuPolicyNic:
		return corev1.DpuMode_NIC_MODE
	case ExpectedMachineDpuPolicyIgnore:
		return corev1.DpuMode_NO_DPU
	default:
		return corev1.DpuMode_DPU_MODE_UNSPECIFIED
	}
}

// FromProto maps Core's DpuMode. Unspecified means Core's default (Inherit);
// unknown values are left empty.
func (p *ExpectedMachineDpuPolicy) FromProto(mode corev1.DpuMode) {
	switch mode {
	case corev1.DpuMode_DPU_MODE_UNSPECIFIED, corev1.DpuMode_DPU_MODE:
		*p = ExpectedMachineDpuPolicyInherit
	case corev1.DpuMode_NIC_MODE:
		*p = ExpectedMachineDpuPolicyNic
	case corev1.DpuMode_NO_DPU:
		*p = ExpectedMachineDpuPolicyIgnore
	default:
		*p = ""
	}
}

// ExpectedMachineBmcIPAllocation selects how the host BMC gets its address,
// independently of any Host or DPU sharing the machine's interface list.
type ExpectedMachineBmcIPAllocation string

// Supported Host BMC policies. Auto uses a configured BMC address when present.
const (
	ExpectedMachineBmcIPAllocationAuto      ExpectedMachineBmcIPAllocation = "Auto"
	ExpectedMachineBmcIPAllocationDynamic   ExpectedMachineBmcIPAllocation = "Dynamic"
	ExpectedMachineBmcIPAllocationFixed     ExpectedMachineBmcIPAllocation = "Fixed"
	ExpectedMachineBmcIPAllocationRetained  ExpectedMachineBmcIPAllocation = "Retained"
	ExpectedMachineBmcIPAllocationPreserved ExpectedMachineBmcIPAllocation = "Preserved"
)

// ToProto returns the selected Host BMC policy. An absent or unsupported
// setting is not an explicit request for Auto.
func (p *ExpectedMachineBmcIPAllocation) ToProto() *corev1.BmcIpAllocationType {
	if p == nil {
		return nil
	}
	switch *p {
	case ExpectedMachineBmcIPAllocationAuto:
		return corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO.Enum()
	case ExpectedMachineBmcIPAllocationDynamic:
		return corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_DYNAMIC.Enum()
	case ExpectedMachineBmcIPAllocationFixed:
		return corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_FIXED.Enum()
	case ExpectedMachineBmcIPAllocationRetained:
		return corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_RETAINED.Enum()
	case ExpectedMachineBmcIPAllocationPreserved:
		return corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_PRESERVED.Enum()
	default:
		return nil
	}
}

// FromProto maps a reported policy. Core treats an explicit Unspecified as
// Auto. An unknown numeric value has no REST spelling.
func (p *ExpectedMachineBmcIPAllocation) FromProto(policy corev1.BmcIpAllocationType) {
	switch policy {
	case corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_UNSPECIFIED, corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO:
		*p = ExpectedMachineBmcIPAllocationAuto
	case corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_DYNAMIC:
		*p = ExpectedMachineBmcIPAllocationDynamic
	case corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_FIXED:
		*p = ExpectedMachineBmcIPAllocationFixed
	case corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_RETAINED:
		*p = ExpectedMachineBmcIPAllocationRetained
	case corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_PRESERVED:
		*p = ExpectedMachineBmcIPAllocationPreserved
	default:
		*p = ""
	}
}

const (
	// ExpectedMachineOrderByDefault default field to be used for ordering when none specified
	ExpectedMachineOrderByDefault = "created"
)

var (
	// ExpectedMachineOrderByFields is a list of valid order by fields for the ExpectedMachine model
	ExpectedMachineOrderByFields = []string{
		"id",
		"site_id",
		"bmc_mac_address",
		"chassis_serial_number",
		"created",
		"updated",
	}
	// ExpectedMachineRelatedEntities is a list of valid relation by fields for the ExpectedMachine model
	ExpectedMachineRelatedEntities = map[string]bool{
		SiteRelationName:    true,
		SkuRelationName:     true,
		MachineRelationName: true,
	}
)

// ExpectedMachine is a record for each bare-metal host expected to be processed by NICo.
//
// The SKU and Machine foreign keys check only the ID. Their relations also
// match `SiteID` so stored associations cannot expose another Site's details.
type ExpectedMachine struct {
	bun.BaseModel `bun:"table:expected_machine,alias:em"`

	ID                       uuid.UUID                  `bun:"id,pk"`
	SiteID                   uuid.UUID                  `bun:"site_id,type:uuid,notnull"`
	Site                     *Site                      `bun:"rel:belongs-to,join:site_id=id"`
	BmcMacAddress            string                     `bun:"bmc_mac_address,notnull"`
	ChassisSerialNumber      string                     `bun:"chassis_serial_number,notnull"`
	SkuID                    *string                    `bun:"sku_id"`
	Sku                      *SKU                       `bun:"rel:belongs-to,join:sku_id=id,join:site_id=site_id"`
	MachineID                *string                    `bun:"machine_id"`
	Machine                  *Machine                   `bun:"rel:belongs-to,join:machine_id=id,join:site_id=site_id"`
	FallbackDpuSerialNumbers []string                   `bun:"fallback_dpu_serial_numbers,array"`
	Interfaces               []ExpectedMachineInterface `bun:"interfaces,type:jsonb,notnull,default:'[]'::jsonb"`
	BmcIpAddress             *string                    `bun:"bmc_ip_address"`
	RackID                   *string                    `bun:"rack_id"`
	Name                     *string                    `bun:"name"`
	Manufacturer             *string                    `bun:"manufacturer"`
	Model                    *string                    `bun:"model"`
	Description              *string                    `bun:"description"`
	ServerName               *string                    `bun:"server_name"`
	SlotID                   *int32                     `bun:"slot_id"`
	TrayIdx                  *int32                     `bun:"tray_idx"`
	HostID                   *int32                     `bun:"host_id"`
	IsDpfEnabled             *bool                      `bun:"is_dpf_enabled"`
	DpuPolicy                *ExpectedMachineDpuPolicy  `bun:"dpu_policy"`
	RetainBmcCredentials     *bool                      `bun:"retain_bmc_credentials"`
	Labels                   Labels                     `bun:"labels,type:jsonb"`
	HostLifecycleProfile     HostLifecycleProfile       `bun:"host_lifecycle_profile,type:jsonb,notnull"`
	Created                  time.Time                  `bun:"created,nullzero,notnull,default:current_timestamp"`
	Updated                  time.Time                  `bun:"updated,nullzero,notnull,default:current_timestamp"`
	CreatedBy                uuid.UUID                  `bun:"type:uuid,notnull"`

	// BmcIpAllocation may be set even when Interfaces has no HostBmc entry.
	BmcIpAllocation *ExpectedMachineBmcIPAllocation `bun:"bmc_ip_allocation"`
}

// ExpectedMachineInterface is host NIC intent persisted by REST and forwarded
// to Core's ExpectedMachine.host_nics field.
type ExpectedMachineInterface struct {
	MacAddress         *string                              `json:"mac_address,omitempty"`
	PhysicalName       *string                              `json:"physical_name,omitempty"`
	LogicalName        *string                              `json:"logical_name,omitempty"`
	NicType            *string                              `json:"nic_type,omitempty"`
	FixedIP            *string                              `json:"fixed_ip,omitempty"`
	FixedMask          *string                              `json:"fixed_mask,omitempty"`
	FixedGateway       *string                              `json:"fixed_gateway,omitempty"`
	Primary            *bool                                `json:"primary,omitempty"`
	NetworkSegmentType *ExpectedInterfaceNetworkSegmentType `json:"network_segment_type,omitempty"`
	Role               *ExpectedInterfaceRole               `json:"role,omitempty"`
	IPAllocation       *ExpectedInterfaceIPAllocation       `json:"ip_allocation,omitempty"`
}

// ToProto converts persisted REST interface intent to Core's wire shape.
func (i ExpectedMachineInterface) ToProto() *corev1.ExpectedHostNic {
	result := &corev1.ExpectedHostNic{
		MacAddress:     i.MacAddress,
		PhysicalIfname: i.PhysicalName,
		LogicalIfname:  i.LogicalName,
		NicType:        i.NicType,
		FixedIp:        i.FixedIP,
		FixedMask:      i.FixedMask,
		FixedGateway:   i.FixedGateway,
		Primary:        i.Primary,
	}
	if i.NetworkSegmentType != nil {
		result.NetworkSegmentType = i.NetworkSegmentType.ToProto().Enum()
	}
	if i.Role != nil {
		result.Role = i.Role.ToProto().Enum()
	}
	if i.IPAllocation != nil {
		result.IpAllocation = i.IPAllocation.ToProto().Enum()
	}
	return result
}

// FromProto replaces this interface with the REST-supported fields from Core.
func (i *ExpectedMachineInterface) FromProto(proto *corev1.ExpectedHostNic) {
	if proto == nil {
		*i = ExpectedMachineInterface{}
		return
	}
	i.MacAddress = proto.MacAddress
	i.PhysicalName = proto.PhysicalIfname
	i.LogicalName = proto.LogicalIfname
	i.NicType = proto.NicType
	i.FixedIP = proto.FixedIp
	i.FixedMask = proto.FixedMask
	i.FixedGateway = proto.FixedGateway
	i.Primary = proto.Primary
	i.NetworkSegmentType = nil
	if proto.NetworkSegmentType != nil {
		i.NetworkSegmentType = new(ExpectedInterfaceNetworkSegmentType)
		i.NetworkSegmentType.FromProto(*proto.NetworkSegmentType)
	}
	i.Role = nil
	if proto.Role != nil {
		i.Role = new(ExpectedInterfaceRole)
		i.Role.FromProto(*proto.Role)
	}
	i.IPAllocation = nil
	if proto.IpAllocation != nil {
		i.IPAllocation = new(ExpectedInterfaceIPAllocation)
		i.IPAllocation.FromProto(*proto.IpAllocation)
	}
}

// HostLifecycleProfile holds per-host lifecycle settings that affect how a host
// progresses through its state machine. It is persisted alongside the
// ExpectedMachine as JSONB and mirrored to Core via the workflow proto.
type HostLifecycleProfile struct {
	// DisableLockdown, when non-nil, controls whether the host is locked down
	// during lifecycle management. A nil value means the setting is unset, so
	// Core preserves its existing value (patch semantics).
	DisableLockdown *bool `json:"disable_lockdown,omitempty"`
	// RetainHBNConfigOnBoot, when non-nil, controls whether the machine is designated as
	// to retain HBN config on boot. This allows the machine to boot while
	// NICO's DHCP and gRPC services are unavailable. A nil value means the
	// setting is unset, so Core preserves
	// its existing value (patch semantics).
	RetainHBNConfigOnBoot *bool `json:"retain_hbn_config_on_boot,omitempty"`
}

// HasSetFields reports whether the profile carries at least one explicitly set
// field. Keep this method in sync when adding fields to HostLifecycleProfile so
// update paths do not mistake an empty patch object for a requested write.
func (h HostLifecycleProfile) HasSetFields() bool {
	return h.DisableLockdown != nil || h.RetainHBNConfigOnBoot != nil
}

// ToProto returns the workflow proto for this profile, or nil when no setting
// is present so the outer field stays unset and Core preserves its DB value.
func (h HostLifecycleProfile) ToProto() *corev1.HostLifecycleProfile {
	if !h.HasSetFields() {
		return nil
	}
	return &corev1.HostLifecycleProfile{
		DisableLockdown:       h.DisableLockdown,
		RetainHbnConfigOnBoot: h.RetainHBNConfigOnBoot,
	}
}

// FromProto populates the receiver from a workflow proto profile. A nil proto
// clears the receiver to its zero value.
func (h *HostLifecycleProfile) FromProto(proto *corev1.HostLifecycleProfile) {
	if proto == nil {
		*h = HostLifecycleProfile{}
		return
	}
	h.DisableLockdown = proto.DisableLockdown
	h.RetainHBNConfigOnBoot = proto.RetainHbnConfigOnBoot
}

// ExpectedMachineCredentials carries the BMC credentials for one
// ExpectedMachine. They live in their own type because they aren't stored
// in the DB record and have to be threaded through to ToProto separately.
type ExpectedMachineCredentials struct {
	Username *string
	Password *string
}

// ToProto builds the workflow proto for this ExpectedMachine. BMC
// credentials are passed in because they aren't persisted on the record;
// labels are read from em.Labels.
func (em *ExpectedMachine) ToProto(creds ExpectedMachineCredentials) *corev1.ExpectedMachine {
	proto := &corev1.ExpectedMachine{
		Id:                       &corev1.UUID{Value: em.ID.String()},
		BmcMacAddress:            em.BmcMacAddress,
		ChassisSerialNumber:      em.ChassisSerialNumber,
		FallbackDpuSerialNumbers: em.FallbackDpuSerialNumbers,
		SkuId:                    em.SkuID,
		BmcIpAllocation:          em.BmcIpAllocation.ToProto(),
	}
	proto.HostNics = make([]*corev1.ExpectedHostNic, 0, len(em.Interfaces))
	for _, expectedInterface := range em.Interfaces {
		proto.HostNics = append(proto.HostNics, expectedInterface.ToProto())
	}

	if em.BmcIpAddress != nil {
		proto.BmcIpAddress = em.BmcIpAddress
	}
	if em.RackID != nil {
		proto.RackId = &corev1.RackId{Id: *em.RackID}
	}
	if em.Name != nil {
		proto.Name = em.Name
	}
	if em.Manufacturer != nil {
		proto.Manufacturer = em.Manufacturer
	}
	if em.Model != nil {
		proto.Model = em.Model
	}
	if em.Description != nil {
		proto.Description = em.Description
	}
	if em.ServerName != nil {
		proto.ServerName = em.ServerName
	}
	if em.SlotID != nil {
		proto.SlotId = em.SlotID
	}
	if em.TrayIdx != nil {
		proto.TrayIdx = em.TrayIdx
	}
	if em.HostID != nil {
		proto.HostId = em.HostID
	}
	if em.IsDpfEnabled != nil {
		proto.IsDpfEnabled = em.IsDpfEnabled
	}
	if em.DpuPolicy != nil {
		mode := em.DpuPolicy.ToProto()
		proto.DpuMode = &mode
	}
	// A NULL value stays omitted.
	proto.BmcRetainCredentials = em.RetainBmcCredentials
	proto.HostLifecycleProfile = em.HostLifecycleProfile.ToProto()

	if creds.Username != nil {
		proto.BmcUsername = *creds.Username
	}
	if creds.Password != nil {
		proto.BmcPassword = *creds.Password
	}

	metadata := &corev1.Metadata{
		Labels: expectedComponentLabelsInput{
			Manufacturer: em.Manufacturer,
			Model:        em.Model,
			SlotID:       em.SlotID,
			TrayIdx:      em.TrayIdx,
			HostID:       em.HostID,
			Labels:       em.Labels,
		}.ToProto(),
	}
	if em.Name != nil {
		metadata.Name = *em.Name
	}
	if em.Description != nil {
		metadata.Description = *em.Description
	}
	proto.Metadata = metadata

	return proto
}

// EffectiveDpuPolicy reports the effective policy. A NULL value means
// Inherit, matching Core's default.
func (em *ExpectedMachine) EffectiveDpuPolicy() ExpectedMachineDpuPolicy {
	if em.DpuPolicy == nil {
		return ExpectedMachineDpuPolicyInherit
	}
	return *em.DpuPolicy
}

// RetainsBmcCredentials reports the effective setting. A NULL value is
// treated as false, matching Core.
func (em *ExpectedMachine) RetainsBmcCredentials() bool {
	return em.RetainBmcCredentials != nil && *em.RetainBmcCredentials
}

// FromProto populates this ExpectedMachine from a workflow proto reported
// by a Site. linkedMachineID, when non-nil, is the ID of the Machine
// matched by BmcMacAddress (resolved by the caller from a separate lookup
// table). A nil proto is a no-op. An invalid or missing proto.Id leaves
// em.ID unchanged so the caller can validate the proto's UUID before
// calling.
// Name and description come from `Metadata`; empty strings become nil.
func (em *ExpectedMachine) FromProto(proto *corev1.ExpectedMachine, linkedMachineID *string) {
	if proto == nil {
		return
	}
	if proto.Id != nil {
		if id, err := uuid.Parse(proto.Id.Value); err == nil {
			em.ID = id
		}
	}
	em.BmcMacAddress = proto.BmcMacAddress
	em.ChassisSerialNumber = proto.ChassisSerialNumber
	em.SkuID = proto.SkuId
	em.MachineID = linkedMachineID
	em.FallbackDpuSerialNumbers = proto.FallbackDpuSerialNumbers
	em.Interfaces = make([]ExpectedMachineInterface, 0, len(proto.HostNics))
	for _, expectedInterface := range proto.HostNics {
		var restInterface ExpectedMachineInterface
		restInterface.FromProto(expectedInterface)
		em.Interfaces = append(em.Interfaces, restInterface)
	}
	em.BmcIpAddress = proto.BmcIpAddress
	em.BmcIpAllocation = nil
	if proto.BmcIpAllocation != nil {
		var policy ExpectedMachineBmcIPAllocation
		policy.FromProto(*proto.BmcIpAllocation)
		em.BmcIpAllocation = cutil.GetPtrIfNotZero(policy)
	}
	if proto.RackId != nil {
		rackID := proto.RackId.Id
		em.RackID = &rackID
	} else {
		em.RackID = nil
	}
	em.Name = cutil.GetPtrIfNotZero(proto.Metadata.GetName())
	em.Manufacturer = proto.Manufacturer
	em.Model = proto.Model
	em.Description = cutil.GetPtrIfNotZero(proto.Metadata.GetDescription())
	em.ServerName = cutil.GetPtrIfNotZero(proto.GetServerName())
	em.SlotID = proto.SlotId
	em.TrayIdx = proto.TrayIdx
	em.HostID = proto.HostId
	em.Labels.FromProto(proto.Metadata.GetLabels())
	em.IsDpfEnabled = proto.IsDpfEnabled
	// Core omits DpuMode for its default policy, so nil also means Inherit.
	policy := ExpectedMachineDpuPolicyInherit
	if proto.DpuMode != nil {
		policy.FromProto(*proto.DpuMode)
	}
	em.DpuPolicy = &policy
	if policy == "" {
		em.DpuPolicy = nil
	}
	em.RetainBmcCredentials = proto.BmcRetainCredentials
	em.HostLifecycleProfile.FromProto(proto.GetHostLifecycleProfile())
}

// ExpectedMachineCreateInput is also persisted by pending batch recovery. Keep
// its explicit JSON names stable across Go field renames.
type ExpectedMachineCreateInput struct {
	ExpectedMachineID        uuid.UUID                  `json:"ExpectedMachineID"`
	SiteID                   uuid.UUID                  `json:"SiteID"`
	BmcMacAddress            string                     `json:"BmcMacAddress"`
	ChassisSerialNumber      string                     `json:"ChassisSerialNumber"`
	SkuID                    *string                    `json:"SkuID"`
	MachineID                *string                    `json:"MachineID"`
	FallbackDpuSerialNumbers []string                   `json:"FallbackDpuSerialNumbers"`
	Interfaces               []ExpectedMachineInterface `json:"Interfaces"`
	BmcIpAddress             *string                    `json:"BmcIpAddress"`
	RackID                   *string                    `json:"RackID"`
	Name                     *string                    `json:"Name"`
	Manufacturer             *string                    `json:"Manufacturer"`
	Model                    *string                    `json:"Model"`
	Description              *string                    `json:"Description"`
	ServerName               *string                    `json:"ServerName"`
	SlotID                   *int32                     `json:"SlotID"`
	TrayIdx                  *int32                     `json:"TrayIdx"`
	HostID                   *int32                     `json:"HostID"`
	Labels                   map[string]string          `json:"Labels"`
	IsDpfEnabled             *bool                      `json:"IsDpfEnabled"`
	DpuPolicy                *ExpectedMachineDpuPolicy  `json:"DpuPolicy"`
	RetainBmcCredentials     *bool                      `json:"RetainBmcCredentials"`
	HostLifecycleProfile     HostLifecycleProfile       `json:"HostLifecycleProfile"`
	CreatedBy                uuid.UUID                  `json:"CreatedBy"`

	// BmcIpAllocation is optional in both new requests and stored pending batches.
	BmcIpAllocation *ExpectedMachineBmcIPAllocation `json:"BmcIpAllocation"`
}

// ToExpectedMachine constructs the nonsecret record sent to Core or stored after confirmation.
func (input ExpectedMachineCreateInput) ToExpectedMachine() ExpectedMachine {
	dpuPolicy := ExpectedMachineDpuPolicyInherit
	if input.DpuPolicy != nil {
		dpuPolicy = *input.DpuPolicy
	}

	return ExpectedMachine{
		ID:                       input.ExpectedMachineID,
		SiteID:                   input.SiteID,
		BmcMacAddress:            input.BmcMacAddress,
		ChassisSerialNumber:      input.ChassisSerialNumber,
		SkuID:                    input.SkuID,
		MachineID:                input.MachineID,
		FallbackDpuSerialNumbers: input.FallbackDpuSerialNumbers,
		Interfaces:               input.Interfaces,
		BmcIpAddress:             input.BmcIpAddress,
		BmcIpAllocation:          input.BmcIpAllocation,
		RackID:                   input.RackID,
		Name:                     input.Name,
		Manufacturer:             input.Manufacturer,
		Model:                    input.Model,
		Description:              input.Description,
		ServerName:               input.ServerName,
		SlotID:                   input.SlotID,
		TrayIdx:                  input.TrayIdx,
		HostID:                   input.HostID,
		Labels:                   input.Labels,
		IsDpfEnabled:             input.IsDpfEnabled,
		// Default omitted create inputs to Inherit and false.
		DpuPolicy:            &dpuPolicy,
		RetainBmcCredentials: cutil.GetPtr(input.RetainBmcCredentials != nil && *input.RetainBmcCredentials),
		HostLifecycleProfile: input.HostLifecycleProfile,
		CreatedBy:            input.CreatedBy,
	}
}

// ExpectedMachineUpdateInput input parameters for Update method
type ExpectedMachineUpdateInput struct {
	ExpectedMachineID        uuid.UUID
	BmcMacAddress            *string
	ChassisSerialNumber      *string
	SkuID                    *string
	MachineID                *string
	FallbackDpuSerialNumbers []string
	Interfaces               []ExpectedMachineInterface
	BmcIpAddress             *string
	BmcIpAllocation          *ExpectedMachineBmcIPAllocation
	RackID                   *string
	Name                     *string
	Manufacturer             *string
	Model                    *string
	Description              *string
	ServerName               *string
	SlotID                   *int32
	TrayIdx                  *int32
	HostID                   *int32
	Labels                   map[string]string
	IsDpfEnabled             *bool
	DpuPolicy                *ExpectedMachineDpuPolicy
	RetainBmcCredentials     *bool
	HostLifecycleProfile     *HostLifecycleProfile
}

// ExpectedMachineClearInput input parameters for Clear method
type ExpectedMachineClearInput struct {
	ExpectedMachineID        uuid.UUID
	SkuID                    bool
	MachineID                bool
	FallbackDpuSerialNumbers bool
	BmcIpAddress             bool
	BmcIpAllocation          bool
	RackID                   bool
	Name                     bool
	Manufacturer             bool
	Model                    bool
	Description              bool
	ServerName               bool
	SlotID                   bool
	TrayIdx                  bool
	HostID                   bool
	Labels                   bool
}

// ExpectedMachineFilterInput filtering options for GetAll method
type ExpectedMachineFilterInput struct {
	ExpectedMachineIDs   []uuid.UUID
	SiteIDs              []uuid.UUID
	BmcMacAddresses      []string
	ChassisSerialNumbers []string
	SkuIDs               []string
	MachineIDs           []string
	SearchQuery          *string
}

var _ bun.BeforeAppendModelHook = (*ExpectedMachine)(nil)

// BeforeAppendModel is a hook that is called before the model is appended to the query
func (em *ExpectedMachine) BeforeAppendModel(ctx context.Context, query bun.Query) error {
	switch query.(type) {
	case *bun.InsertQuery:
		em.Created = db.GetCurTime()
		em.Updated = db.GetCurTime()
	case *bun.UpdateQuery:
		em.Updated = db.GetCurTime()
	}
	return nil
}

var _ bun.BeforeCreateTableHook = (*ExpectedMachine)(nil)

// BeforeCreateTable is a hook that is called before the table is created
// This is only used in tests
func (em *ExpectedMachine) BeforeCreateTable(ctx context.Context, query *bun.CreateTableQuery) error {
	query.ForeignKey(`("site_id") REFERENCES "site" ("id")`).
		ForeignKey(`("sku_id") REFERENCES "sku" ("id")`).
		ForeignKey(`("machine_id") REFERENCES "machine" ("id")`)
	return nil
}

// ExpectedMachineDAO is an interface for interacting with the ExpectedMachine model
type ExpectedMachineDAO interface {
	// Create used to create new row
	Create(ctx context.Context, tx *db.Tx, input ExpectedMachineCreateInput) (*ExpectedMachine, error)
	// CreateMultiple used to create multiple rows
	CreateMultiple(ctx context.Context, tx *db.Tx, inputs []ExpectedMachineCreateInput) ([]ExpectedMachine, error)
	// Update used to update row
	Update(ctx context.Context, tx *db.Tx, input ExpectedMachineUpdateInput) (*ExpectedMachine, error)
	// UpdateMultiple used to update multiple rows
	UpdateMultiple(ctx context.Context, tx *db.Tx, inputs []ExpectedMachineUpdateInput) ([]ExpectedMachine, error)
	// Delete used to delete row
	Delete(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID) error
	// DeleteIfUnchanged deletes only the version observed by inventory reconciliation.
	// It returns false if the row changed or no longer exists.
	DeleteIfUnchanged(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID, updated time.Time) (bool, error)
	// DeleteAll deletes all rows matching a required filter
	DeleteAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput) error
	// ReplaceAll replaces all rows matching a required filter
	ReplaceAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, inputs []ExpectedMachineCreateInput) ([]ExpectedMachine, error)
	// Clear used to clear fields in the row
	Clear(ctx context.Context, tx *db.Tx, input ExpectedMachineClearInput) (*ExpectedMachine, error)
	// GetAll returns all the rows based on the filter and page inputs
	GetAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, page paginator.PageInput, includeRelations []string) ([]ExpectedMachine, int, error)
	// GetAllIDsAndUpdated returns the ID and `Updated` timestamp of all rows matching the filter
	GetAllIDsAndUpdated(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput) ([]ExpectedComponentIDAndUpdated, error)
	// GetDistinctLabelKeys returns the distinct label keys based on the filter and page inputs
	GetDistinctLabelKeys(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, page paginator.PageInput) ([]string, int, error)
	// GetDistinctLabelValues returns the distinct values for a label key based on the filter and page inputs
	GetDistinctLabelValues(ctx context.Context, tx *db.Tx, labelKey string, filter ExpectedMachineFilterInput, page paginator.PageInput) ([]string, int, error)
	// Get returns row for specified ID
	Get(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID, includeRelations []string, forUpdate bool) (*ExpectedMachine, error)
	// LockForUpdate locks rows in canonical ID order for the transaction
	LockForUpdate(ctx context.Context, tx *db.Tx, expectedMachineIDs []uuid.UUID) error
}

// ExpectedMachineSQLDAO is an implementation of the ExpectedMachineDAO interface
type ExpectedMachineSQLDAO struct {
	dbSession *db.Session

	ExpectedMachineDAO
}

// Create creates a new ExpectedMachine from the given parameters
// The returned ExpectedMachine will not have any related structs filled in.
// Since there are 2 operations (INSERT, SELECT), it is required that
// this library call happens within a transaction
func (emsd ExpectedMachineSQLDAO) Create(ctx context.Context, tx *db.Tx, input ExpectedMachineCreateInput) (_ *ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.Create")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	results, err := emsd.CreateMultiple(ctx, tx, []ExpectedMachineCreateInput{input})
	if err != nil {
		return nil, err
	}
	return &results[0], nil
}

// CreateMultiple creates multiple ExpectedMachines from the given parameters
// The returned ExpectedMachines will not have any related structs filled in.
// Since there are 2 operations (INSERT, SELECT), it is required that
// this library call happens within a transaction
func (emsd ExpectedMachineSQLDAO) CreateMultiple(ctx context.Context, tx *db.Tx, inputs []ExpectedMachineCreateInput) (_ []ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.CreateMultiple")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	if len(inputs) == 0 {
		return []ExpectedMachine{}, nil
	}

	expectedMachines := make([]ExpectedMachine, 0, len(inputs))
	ids := make([]uuid.UUID, 0, len(inputs))

	// NOTE: since Expected Machine can be created by NICo or Cloud API the caller MUST provide the ID.
	for _, input := range inputs {
		em := input.ToExpectedMachine()
		expectedMachines = append(expectedMachines, em)
		ids = append(ids, em.ID)
	}

	// Add summary tracing attributes
	if len(inputs) > 0 {
		cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("first_id", ids[0].String()))
		if len(ids) > 1 {
			cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("last_id", ids[len(ids)-1].String()))
		}
	}

	_, err := db.GetIDB(tx, emsd.dbSession).NewInsert().Model(&expectedMachines).Exec(ctx)
	if err != nil {
		return nil, err
	}

	// Fetch the created expected machines
	var result []ExpectedMachine
	err = db.GetIDB(tx, emsd.dbSession).NewSelect().Model(&result).Where("em.id IN (?)", bun.In(ids)).Scan(ctx)
	if err != nil {
		return nil, err
	}

	// Sort result to match input order (O(n) direct index placement)
	// This check should never fail since we just inserted these records with the exact ids
	if len(result) != len(ids) {
		return nil, fmt.Errorf("unexpected result count: got %d, expected %d", len(result), len(ids))
	}
	idToIndex := make(map[uuid.UUID]int, len(ids))
	for i, id := range ids {
		idToIndex[id] = i
	}
	sorted := make([]ExpectedMachine, len(result))
	for _, item := range result {
		sorted[idToIndex[item.ID]] = item
	}

	return sorted, nil
}

// Get returns an ExpectedMachine by ID
// returns db.ErrDoesNotExist error if the record is not found
func (emsd ExpectedMachineSQLDAO) Get(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID, includeRelations []string, forUpdate bool) (_ *ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.Get")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()
	cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("id", expectedMachineID.String()))

	em := &ExpectedMachine{}

	query := db.GetIDB(tx, emsd.dbSession).NewSelect().Model(em).Where("em.id = ?", expectedMachineID)

	if forUpdate {
		query = query.For("UPDATE")
	}

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	err := query.Scan(ctx)
	if err != nil {
		if err == sql.ErrNoRows {
			return nil, db.ErrDoesNotExist
		}
		return nil, err
	}

	return em, nil
}

// LockForUpdate locks ExpectedMachine rows in canonical ID order until the
// transaction completes. Batch writers call this before any row-specific
// writes so later operations cannot acquire overlapping row sets in a
// conflicting order.
func (emsd ExpectedMachineSQLDAO) LockForUpdate(ctx context.Context, tx *db.Tx, expectedMachineIDs []uuid.UUID) (retErr error) {
	if tx == nil {
		return errors.New("transaction is required to lock ExpectedMachine rows")
	}
	if len(expectedMachineIDs) == 0 {
		return nil
	}

	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.LockForUpdate")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	uniqueIDs := make([]uuid.UUID, 0, len(expectedMachineIDs))
	seenIDs := make(map[uuid.UUID]struct{}, len(expectedMachineIDs))
	for _, expectedMachineID := range expectedMachineIDs {
		if _, seen := seenIDs[expectedMachineID]; seen {
			continue
		}
		seenIDs[expectedMachineID] = struct{}{}
		uniqueIDs = append(uniqueIDs, expectedMachineID)
	}

	var locked []ExpectedMachine
	err := db.GetIDB(tx, emsd.dbSession).
		NewSelect().
		Model(&locked).
		Column("id").
		Where("em.id IN (?)", bun.In(uniqueIDs)).
		OrderExpr("em.id ASC").
		For("UPDATE").
		Scan(ctx)
	if err != nil {
		return err
	}
	if len(locked) != len(uniqueIDs) {
		lockedIDs := make(map[uuid.UUID]struct{}, len(locked))
		for _, expectedMachine := range locked {
			lockedIDs[expectedMachine.ID] = struct{}{}
		}
		missingIDs := make([]uuid.UUID, 0, len(uniqueIDs)-len(locked))
		for _, expectedMachineID := range uniqueIDs {
			if _, ok := lockedIDs[expectedMachineID]; !ok {
				missingIDs = append(missingIDs, expectedMachineID)
			}
		}
		return fmt.Errorf("ExpectedMachine rows %v were not found while locking: %w", missingIDs, db.ErrDoesNotExist)
	}

	return nil
}

// setQueryWithFilter populates the lookup query based on specified filter
func (emsd ExpectedMachineSQLDAO) setQueryWithFilter(filter ExpectedMachineFilterInput, query *bun.SelectQuery, expectedMachineDAOSpan otrace.Span) (*bun.SelectQuery, error) {
	if filter.SiteIDs != nil {
		query = query.Where("em.site_id IN (?)", bun.In(filter.SiteIDs))
	}

	if filter.ExpectedMachineIDs != nil {
		query = query.Where("em.id IN (?)", bun.In(filter.ExpectedMachineIDs))
	}

	if filter.BmcMacAddresses != nil {
		query = query.Where("em.bmc_mac_address IN (?)", bun.In(filter.BmcMacAddresses))
	}

	if filter.ChassisSerialNumbers != nil {
		query = query.Where("em.chassis_serial_number IN (?)", bun.In(filter.ChassisSerialNumbers))
	}

	if filter.SkuIDs != nil {
		query = query.Where("em.sku_id IN (?)", bun.In(filter.SkuIDs))
	}

	if filter.MachineIDs != nil {
		query = query.Where("em.machine_id IN (?)", bun.In(filter.MachineIDs))
	}

	searchQuery, searchTokens, ok := db.NormalizeSearchQuery(filter.SearchQuery)
	if ok {
		query = query.WhereGroup(" AND ", func(q *bun.SelectQuery) *bun.SelectQuery {
			return q.
				Where("to_tsvector('english', (coalesce(em.bmc_mac_address, ' ') || ' ' || coalesce(em.chassis_serial_number, ' ') || ' ' || coalesce(em.sku_id, ' ') || ' ' || coalesce(em.machine_id, ' ') || ' ' || coalesce(em.fallback_dpu_serial_numbers::text, ' ') || ' ' || coalesce(em.labels::text, ' '))) @@ to_tsquery('english', ?)", *searchTokens).
				WhereOr("em.bmc_mac_address ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.chassis_serial_number ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.sku_id ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.machine_id ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.fallback_dpu_serial_numbers::text ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.labels::text ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.id::text ILIKE ?", "%"+searchQuery+"%").
				WhereOr("em.site_id::text ILIKE ?", "%"+searchQuery+"%")
		})
		cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("search_query", searchQuery))
	}

	return query, nil
}

// GetAll returns all ExpectedMachines based on the filter and paging
// Errors are returned only when there is a db related error
// If records not found, then error is nil, but length of returned slice is 0
// If orderBy is nil, then records are ordered by column specified in ExpectedMachineOrderByDefault in ascending order
func (emsd ExpectedMachineSQLDAO) GetAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, page paginator.PageInput, includeRelations []string) (_ []ExpectedMachine, _ int, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.GetAll")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	var expectedMachines []ExpectedMachine

	if filter.ExpectedMachineIDs != nil && len(filter.ExpectedMachineIDs) == 0 {
		return expectedMachines, 0, nil
	}

	query := db.GetIDB(tx, emsd.dbSession).NewSelect().Model(&expectedMachines)

	query, err := emsd.setQueryWithFilter(filter, query, expectedMachineDAOSpan)
	if err != nil {
		return expectedMachines, 0, err
	}

	// Apply relations if requested
	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	// If no order is passed, set default order to make sure objects return always in the same order and pagination works properly
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(ExpectedMachineOrderByDefault)
	}

	expectedMachinePaginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, ExpectedMachineOrderByFields)
	if err != nil {
		return nil, 0, err
	}

	err = expectedMachinePaginator.Query.Limit(expectedMachinePaginator.Limit).Offset(expectedMachinePaginator.Offset).Scan(ctx)
	if err != nil {
		return nil, 0, err
	}

	return expectedMachines, expectedMachinePaginator.Total, nil
}

// GetAllIDsAndUpdated returns the ID and `Updated` timestamp of all ExpectedMachines matching the filter,
// ordered by creation time, then ID
// The returned slice is empty but not nil when no ExpectedMachines match
func (emsd ExpectedMachineSQLDAO) GetAllIDsAndUpdated(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput) (_ []ExpectedComponentIDAndUpdated, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.GetAllIDsAndUpdated")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	idsAndUpdated := []ExpectedComponentIDAndUpdated{}

	if filter.ExpectedMachineIDs != nil && len(filter.ExpectedMachineIDs) == 0 {
		return idsAndUpdated, nil
	}

	query := db.GetIDB(tx, emsd.dbSession).NewSelect().Model((*ExpectedMachine)(nil)).Column("id", "updated")

	query, err := emsd.setQueryWithFilter(filter, query, expectedMachineDAOSpan)
	if err != nil {
		return nil, err
	}

	err = query.Order("em.created", "em.id").Scan(ctx, &idsAndUpdated)
	if err != nil {
		return nil, err
	}

	return idsAndUpdated, nil
}

// GetDistinctLabelKeys returns paginated, distinct ExpectedMachine label keys.
func (emsd ExpectedMachineSQLDAO) GetDistinctLabelKeys(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, page paginator.PageInput) (_ []string, _ int, retErr error) {
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.GetDistinctLabelKeys")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	keys := []string{}
	if filter.SiteIDs != nil && len(filter.SiteIDs) == 0 {
		return keys, 0, nil
	}

	idb := db.GetIDB(tx, emsd.dbSession)
	distinctQuery := idb.NewSelect().
		TableExpr("expected_machine AS em").
		ColumnExpr("DISTINCT label.key AS key").
		Join("CROSS JOIN LATERAL jsonb_object_keys(CASE WHEN jsonb_typeof(em.labels) = 'object' THEN em.labels ELSE '{}'::jsonb END) AS label(key)")

	distinctQuery, err := emsd.setQueryWithFilter(filter, distinctQuery, expectedMachineDAOSpan)
	if err != nil {
		return nil, 0, err
	}

	query := idb.NewSelect().
		TableExpr("(?) AS distinct_expected_machine_label_keys", distinctQuery).
		Column("key")
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(LabelKeyOrderByDefault)
	}
	labelPaginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, LabelKeyOrderByFields)
	if err != nil {
		return nil, 0, err
	}

	err = labelPaginator.Query.Limit(labelPaginator.Limit).Offset(labelPaginator.Offset).Scan(ctx, &keys)
	if err != nil {
		return nil, 0, err
	}
	return keys, labelPaginator.Total, nil
}

// GetDistinctLabelValues returns paginated, distinct ExpectedMachine label values for a label key.
func (emsd ExpectedMachineSQLDAO) GetDistinctLabelValues(ctx context.Context, tx *db.Tx, labelKey string, filter ExpectedMachineFilterInput, page paginator.PageInput) (_ []string, _ int, retErr error) {
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.GetDistinctLabelValues")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()
	cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("label_key", labelKey))

	values := []string{}
	if filter.SiteIDs != nil && len(filter.SiteIDs) == 0 {
		return values, 0, nil
	}

	idb := db.GetIDB(tx, emsd.dbSession)
	distinctQuery := idb.NewSelect().
		TableExpr("expected_machine AS em").
		ColumnExpr("DISTINCT jsonb_extract_path_text(em.labels, ?) AS value", labelKey).
		Where("jsonb_extract_path_text(em.labels, ?) IS NOT NULL", labelKey)

	distinctQuery, err := emsd.setQueryWithFilter(filter, distinctQuery, expectedMachineDAOSpan)
	if err != nil {
		return nil, 0, err
	}

	query := idb.NewSelect().
		TableExpr("(?) AS distinct_expected_machine_label_values", distinctQuery).
		Column("value")
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(LabelValueOrderByDefault)
	}
	labelPaginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, LabelValueOrderByFields)
	if err != nil {
		return nil, 0, err
	}

	err = labelPaginator.Query.Limit(labelPaginator.Limit).Offset(labelPaginator.Offset).Scan(ctx, &values)
	if err != nil {
		return nil, 0, err
	}
	return values, labelPaginator.Total, nil
}

// Update updates specified fields of an existing ExpectedMachine
// The updated fields are assumed to be set to non-null values
// For setting to null values, use: Clear
// since there are 2 operations (UPDATE, SELECT), it is required that
// this library call happens within a transaction
func (emsd ExpectedMachineSQLDAO) Update(ctx context.Context, tx *db.Tx, input ExpectedMachineUpdateInput) (_ *ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.Update")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()
	// Detailed per-field tracing is recorded in the UpdateMultiple child span.

	results, err := emsd.UpdateMultiple(ctx, tx, []ExpectedMachineUpdateInput{input})
	if err != nil {
		return nil, err
	}
	return &results[0], nil
}

// UpdateMultiple updates multiple ExpectedMachines with the given parameters.
// Fields shared by the inputs use one bulk UPDATE. BMC IP and host lifecycle
// profile updates may be omitted by individual rows, so they are applied only
// to the rows that provide them.
// The updated fields are assumed to be set to non-null values.
// Since the updates are followed by a SELECT, this library call must happen
// within a transaction.
func (emsd ExpectedMachineSQLDAO) UpdateMultiple(ctx context.Context, tx *db.Tx, inputs []ExpectedMachineUpdateInput) (_ []ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.UpdateMultiple")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	if len(inputs) == 0 {
		return []ExpectedMachine{}, nil
	}

	// Build expected machines and collect columns to update
	expectedMachines := make([]*ExpectedMachine, 0, len(inputs))
	ids := make([]uuid.UUID, 0, len(inputs))
	columnsSet := make(map[string]bool)
	// `bmc_ip_address` is applied only to rows that provide it. The shared
	// column list would otherwise clear rows whose PATCH input omitted it.
	bmcIPUpdates := make([]*ExpectedMachine, 0, len(inputs))
	var bmcIPAllocationUpdates []*ExpectedMachine
	// Server names have the same omission semantics: update only supplied rows.
	serverNameUpdates := make([]*ExpectedMachine, 0, len(inputs))
	// Zero-DPU REST fields use the same per-row omission semantics as BMC IP.
	dpuPolicyUpdates := make([]*ExpectedMachine, 0, len(inputs))
	// `retain_bmc_credentials` is applied only to rows that provide it, for the
	// same reason as `bmc_ip_address`.
	retainCredentialsUpdates := make([]*ExpectedMachine, 0, len(inputs))
	// host_lifecycle_profile is applied in its own bulk update scoped to only the
	// rows that set it (see below), so rows that omit it keep their existing value.
	hlpUpdates := make([]*ExpectedMachine, 0, len(inputs))

	for _, input := range inputs {
		em := &ExpectedMachine{
			ID: input.ExpectedMachineID,
		}

		if input.BmcMacAddress != nil {
			em.BmcMacAddress = *input.BmcMacAddress
			columnsSet["bmc_mac_address"] = true
		}
		if input.ChassisSerialNumber != nil {
			em.ChassisSerialNumber = *input.ChassisSerialNumber
			columnsSet["chassis_serial_number"] = true
		}
		if input.FallbackDpuSerialNumbers != nil {
			em.FallbackDpuSerialNumbers = input.FallbackDpuSerialNumbers
			columnsSet["fallback_dpu_serial_numbers"] = true
		}
		if input.Interfaces != nil {
			em.Interfaces = input.Interfaces
			columnsSet["interfaces"] = true
		}
		if input.Labels != nil {
			em.Labels = input.Labels
			columnsSet["labels"] = true
		}
		if input.SkuID != nil {
			em.SkuID = input.SkuID
			columnsSet["sku_id"] = true
		}
		if input.MachineID != nil {
			em.MachineID = input.MachineID
			columnsSet["machine_id"] = true
		}
		if input.BmcIpAddress != nil {
			bmcIPUpdates = append(bmcIPUpdates, &ExpectedMachine{
				ID:           input.ExpectedMachineID,
				BmcIpAddress: input.BmcIpAddress,
			})
		}
		if input.BmcIpAllocation != nil {
			bmcIPAllocationUpdates = append(bmcIPAllocationUpdates, &ExpectedMachine{
				ID:              input.ExpectedMachineID,
				BmcIpAllocation: input.BmcIpAllocation,
			})
		}
		if input.RackID != nil {
			em.RackID = input.RackID
			columnsSet["rack_id"] = true
		}
		if input.Name != nil {
			em.Name = input.Name
			columnsSet["name"] = true
		}
		if input.Manufacturer != nil {
			em.Manufacturer = input.Manufacturer
			columnsSet["manufacturer"] = true
		}
		if input.Model != nil {
			em.Model = input.Model
			columnsSet["model"] = true
		}
		if input.Description != nil {
			em.Description = input.Description
			columnsSet["description"] = true
		}
		if input.ServerName != nil {
			serverNameUpdates = append(serverNameUpdates, &ExpectedMachine{
				ID:         input.ExpectedMachineID,
				ServerName: cutil.GetPtrIfNotZero(*input.ServerName),
			})
		}
		if input.SlotID != nil {
			em.SlotID = input.SlotID
			columnsSet["slot_id"] = true
		}
		if input.TrayIdx != nil {
			em.TrayIdx = input.TrayIdx
			columnsSet["tray_idx"] = true
		}
		if input.HostID != nil {
			em.HostID = input.HostID
			columnsSet["host_id"] = true
		}
		if input.IsDpfEnabled != nil {
			em.IsDpfEnabled = input.IsDpfEnabled
			columnsSet["is_dpf_enabled"] = true
		}
		if input.DpuPolicy != nil {
			dpuPolicyUpdates = append(dpuPolicyUpdates, &ExpectedMachine{
				ID:        input.ExpectedMachineID,
				DpuPolicy: input.DpuPolicy,
			})
		}
		if input.RetainBmcCredentials != nil {
			retainCredentialsUpdates = append(retainCredentialsUpdates, &ExpectedMachine{
				ID:                   input.ExpectedMachineID,
				RetainBmcCredentials: input.RetainBmcCredentials,
			})
		}

		expectedMachines = append(expectedMachines, em)
		ids = append(ids, input.ExpectedMachineID)

		// host_lifecycle_profile is deliberately kept out of the shared
		// columnsSet. The bulk UPDATE applies one column list to every row, so
		// folding it in would write the column for rows that omitted it (their
		// model carries the zero value here), silently clearing the persisted
		// profile. Apply it separately only to rows that included the field and
		// merge the JSONB patch below so empty or partial profiles preserve
		// existing stored values.
		if input.HostLifecycleProfile != nil {
			hlpUpdates = append(hlpUpdates, &ExpectedMachine{
				ID:                   input.ExpectedMachineID,
				HostLifecycleProfile: *input.HostLifecycleProfile,
			})
		}
	}

	// Build column list
	columns := make([]string, 0, len(columnsSet)+1)
	for col := range columnsSet {
		columns = append(columns, col)
	}
	columns = append(columns, "updated")

	// Add summary tracing attributes
	if len(inputs) > 0 {
		traceColumns := append([]string(nil), columns...)
		if len(bmcIPUpdates) > 0 {
			traceColumns = append(traceColumns, "bmc_ip_address")
		}
		if len(bmcIPAllocationUpdates) > 0 {
			traceColumns = append(traceColumns, "bmc_ip_allocation")
		}
		if len(serverNameUpdates) > 0 {
			traceColumns = append(traceColumns, "server_name")
		}
		if len(dpuPolicyUpdates) > 0 {
			traceColumns = append(traceColumns, "dpu_policy")
		}
		if len(retainCredentialsUpdates) > 0 {
			traceColumns = append(traceColumns, "retain_bmc_credentials")
		}
		if len(hlpUpdates) > 0 {
			traceColumns = append(traceColumns, "host_lifecycle_profile")
		}
		cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("columns_updated", strings.Join(traceColumns, ",")))
		cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("first_id", ids[0].String()))
		if len(ids) > 1 {
			cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("last_id", ids[len(ids)-1].String()))
		}
	}

	// Execute bulk update
	_, err := db.GetIDB(tx, emsd.dbSession).NewUpdate().
		Model(&expectedMachines).
		Column(columns...).
		Bulk().
		Exec(ctx)
	if err != nil {
		return nil, err
	}

	if len(bmcIPUpdates) > 0 {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model(&bmcIPUpdates).
			Column("bmc_ip_address").
			Bulk().
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	if len(serverNameUpdates) > 0 {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model(&serverNameUpdates).
			Column("server_name").
			Bulk().
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	if len(bmcIPAllocationUpdates) > 0 {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model(&bmcIPAllocationUpdates).
			Column("bmc_ip_allocation").
			Bulk().
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	if len(dpuPolicyUpdates) > 0 {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model(&dpuPolicyUpdates).
			Column("dpu_policy").
			Bulk().
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}
	if len(retainCredentialsUpdates) > 0 {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model(&retainCredentialsUpdates).
			Column("retain_bmc_credentials").
			Bulk().
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	// Apply host_lifecycle_profile only to the rows that provided it. Rows that
	// omitted it are absent here and keep their persisted value. Merge the JSONB
	// patch like Site config updates so an empty object is a no-op and future
	// profile fields can be updated independently.
	for _, em := range hlpUpdates {
		_, err = db.GetIDB(tx, emsd.dbSession).NewUpdate().
			Model((*ExpectedMachine)(nil)).
			Set("host_lifecycle_profile = host_lifecycle_profile || ?::jsonb", em.HostLifecycleProfile).
			Where("id = ?", em.ID).
			Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	// Fetch the updated expected machines
	var result []ExpectedMachine
	err = db.GetIDB(tx, emsd.dbSession).NewSelect().Model(&result).Where("em.id IN (?)", bun.In(ids)).Scan(ctx)
	if err != nil {
		return nil, err
	}

	// Sort result to match input order (O(n) direct index placement)
	// This check should never fail since we just updated these records with the exact ids
	if len(result) != len(ids) {
		return nil, fmt.Errorf("unexpected result count: got %d, expected %d", len(result), len(ids))
	}
	idToIndex := make(map[uuid.UUID]int, len(ids))
	for i, id := range ids {
		idToIndex[id] = i
	}
	sorted := make([]ExpectedMachine, len(result))
	for _, item := range result {
		sorted[idToIndex[item.ID]] = item
	}

	return sorted, nil
}

// Clear sets parameters of an existing ExpectedMachine to null values in db
func (emsd ExpectedMachineSQLDAO) Clear(ctx context.Context, tx *db.Tx, input ExpectedMachineClearInput) (_ *ExpectedMachine, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.Clear")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()

	em := &ExpectedMachine{
		ID: input.ExpectedMachineID,
	}

	updatedFields := []string{}
	if input.SkuID {
		em.SkuID = nil
		updatedFields = append(updatedFields, "sku_id")
	}
	if input.MachineID {
		em.MachineID = nil
		updatedFields = append(updatedFields, "machine_id")
	}
	if input.FallbackDpuSerialNumbers {
		em.FallbackDpuSerialNumbers = nil
		updatedFields = append(updatedFields, "fallback_dpu_serial_numbers")
	}
	if input.BmcIpAddress {
		em.BmcIpAddress = nil
		updatedFields = append(updatedFields, "bmc_ip_address")
	}
	if input.BmcIpAllocation {
		updatedFields = append(updatedFields, "bmc_ip_allocation")
	}
	if input.RackID {
		em.RackID = nil
		updatedFields = append(updatedFields, "rack_id")
	}
	if input.Name {
		em.Name = nil
		updatedFields = append(updatedFields, "name")
	}
	if input.Manufacturer {
		em.Manufacturer = nil
		updatedFields = append(updatedFields, "manufacturer")
	}
	if input.Model {
		em.Model = nil
		updatedFields = append(updatedFields, "model")
	}
	if input.Description {
		em.Description = nil
		updatedFields = append(updatedFields, "description")
	}
	if input.ServerName {
		em.ServerName = nil
		updatedFields = append(updatedFields, "server_name")
	}
	if input.SlotID {
		em.SlotID = nil
		updatedFields = append(updatedFields, "slot_id")
	}
	if input.TrayIdx {
		em.TrayIdx = nil
		updatedFields = append(updatedFields, "tray_idx")
	}
	if input.HostID {
		em.HostID = nil
		updatedFields = append(updatedFields, "host_id")
	}
	if input.Labels {
		em.Labels = nil
		updatedFields = append(updatedFields, "labels")
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		_, err := db.GetIDB(tx, emsd.dbSession).NewUpdate().Model(em).Column(updatedFields...).Where("id = ?", input.ExpectedMachineID).Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nv, err := emsd.Get(ctx, tx, input.ExpectedMachineID, nil, false)
	if err != nil {
		return nil, err
	}
	return nv, nil
}

// Delete deletes an ExpectedMachine by ID
// Error is returned only if there is a db error
func (emsd ExpectedMachineSQLDAO) Delete(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID) (retErr error) {
	// Create a child span and set the attributes for current request
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.Delete")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()
	cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("id", expectedMachineID.String()))

	em := &ExpectedMachine{
		ID: expectedMachineID,
	}

	var err error

	_, err = db.GetIDB(tx, emsd.dbSession).NewDelete().Model(em).Where("id = ?", expectedMachineID).Exec(ctx)
	if err != nil {
		return err
	}

	return nil
}

// DeleteIfUnchanged deletes a row only if its Updated timestamp matches updated.
// It returns false if the row changed or no longer exists.
func (emsd ExpectedMachineSQLDAO) DeleteIfUnchanged(ctx context.Context, tx *db.Tx, expectedMachineID uuid.UUID, updated time.Time) (_ bool, retErr error) {
	ctx, expectedMachineDAOSpan := cotel.StartSpan(ctx, "ExpectedMachineDAO.DeleteIfUnchanged")
	defer func() { cotel.EndSpan(expectedMachineDAOSpan, retErr) }()
	cotel.SetAttribute(expectedMachineDAOSpan, attribute.String("id", expectedMachineID.String()))

	result, err := db.GetIDB(tx, emsd.dbSession).NewDelete().Model((*ExpectedMachine)(nil)).
		Where("id = ?", expectedMachineID).Where("updated = ?", updated).Exec(ctx)
	if err != nil {
		return false, err
	}
	count, err := result.RowsAffected()
	return count > 0, err
}

// DeleteAll deletes all ExpectedMachines matching the supplied filter. An
// empty filter is rejected so callers cannot accidentally wipe every Site.
func (emsd ExpectedMachineSQLDAO) DeleteAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput) (retErr error) {
	ctx, span := cotel.StartSpan(ctx, "ExpectedMachineDAO.DeleteAll")
	defer func() { cotel.EndSpan(span, retErr) }()

	query := db.GetIDB(tx, emsd.dbSession).NewDelete().Model((*ExpectedMachine)(nil))
	hasFilter := false
	if filter.SiteIDs != nil {
		query = query.Where("site_id IN (?)", bun.In(filter.SiteIDs))
		hasFilter = true
	}
	if filter.ExpectedMachineIDs != nil {
		query = query.Where("id IN (?)", bun.In(filter.ExpectedMachineIDs))
		hasFilter = true
	}
	if filter.BmcMacAddresses != nil {
		query = query.Where("bmc_mac_address IN (?)", bun.In(filter.BmcMacAddresses))
		hasFilter = true
	}
	if filter.ChassisSerialNumbers != nil {
		query = query.Where("chassis_serial_number IN (?)", bun.In(filter.ChassisSerialNumbers))
		hasFilter = true
	}
	if !hasFilter {
		return db.ErrInvalidParams
	}

	_, err := query.Exec(ctx)
	return err
}

// ReplaceAll atomically deletes all matching ExpectedMachines and creates the
// supplied replacement set in the caller's transaction.
func (emsd ExpectedMachineSQLDAO) ReplaceAll(ctx context.Context, tx *db.Tx, filter ExpectedMachineFilterInput, inputs []ExpectedMachineCreateInput) (_ []ExpectedMachine, retErr error) {
	ctx, span := cotel.StartSpan(ctx, "ExpectedMachineDAO.ReplaceAll")
	defer func() { cotel.EndSpan(span, retErr) }()
	cotel.SetAttribute(span, attribute.Int("batch_size", len(inputs)))

	err := emsd.DeleteAll(ctx, tx, filter)
	if err != nil {
		return nil, err
	}
	if len(inputs) == 0 {
		return []ExpectedMachine{}, nil
	}
	return emsd.CreateMultiple(ctx, tx, inputs)
}

// NewExpectedMachineDAO returns a new ExpectedMachineDAO
func NewExpectedMachineDAO(dbSession *db.Session) ExpectedMachineDAO {
	return &ExpectedMachineSQLDAO{
		dbSession: dbSession,
	}
}
