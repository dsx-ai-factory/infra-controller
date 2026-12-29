// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"errors"
	"net/netip"
	"regexp"
	"strings"
	"time"

	"github.com/google/uuid"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

var (
	expectedMachineInterfaceMACRegexp          = regexp.MustCompile(`^([0-9A-Fa-f]{2}[:-]){5}([0-9A-Fa-f]{2})$`)
	expectedMachineInterfacePhysicalNameRegexp = regexp.MustCompile(`^[A-Za-z0-9_.:-]+$`)
	expectedMachineInterfaceLogicalNameRegexp  = regexp.MustCompile(`^[A-Za-z0-9_.-]+$`)
)

const validationErrorExpectedMachineDpuPolicy = "must be Inherit, Nic, or Ignore"

// expectedMachineDpuPolicies lists the accepted dpuPolicy values for validation.
var expectedMachineDpuPolicies = []any{
	cdbm.ExpectedMachineDpuPolicyInherit,
	cdbm.ExpectedMachineDpuPolicyNic,
	cdbm.ExpectedMachineDpuPolicyIgnore,
}

const validationErrorExpectedMachineInterfaceMAC = "must be a MAC address of six colon- or hyphen-separated octets"

// APIExpectedMachineInterfaceMacAddressIdentifier is a MAC address that
// identifies an Expected Machine interface.
type APIExpectedMachineInterfaceMacAddressIdentifier string

// ToDBModel returns the uppercase colon-separated spelling that REST stores.
func (mac APIExpectedMachineInterfaceMacAddressIdentifier) ToDBModel() string {
	return strings.ToUpper(strings.ReplaceAll(string(mac), "-", ":"))
}

// APIExpectedMachineInterfaceAstraIdentifier identifies an interface on an
// Astra host by the names Cerebro assigns to it.
type APIExpectedMachineInterfaceAstraIdentifier struct {
	// PhysicalName is the physical interface name in Cerebro, for example C1-1-L1
	PhysicalName string `json:"physicalName"`
	// LogicalName is the optional logical interface name, for example eth_r0_p0
	LogicalName *string `json:"logicalName"`
}

// Validate applies the name rules Core enforces in
// ExpectedInterface::validate_ifnames. Keep the two in sync.
func (a APIExpectedMachineInterfaceAstraIdentifier) Validate() error {
	return validation.ValidateStruct(&a,
		validation.Field(&a.PhysicalName,
			validation.Required.Error(validationErrorValueRequired),
			validation.Match(expectedMachineInterfacePhysicalNameRegexp).Error("may contain only ASCII letters, digits, '_', '.', ':' and '-'")),
		validation.Field(&a.LogicalName,
			validation.NilOrNotEmpty.Error("LogicalName cannot be empty"),
			validation.Length(1, 127).Error("must be at most 127 characters"),
			validation.Match(expectedMachineInterfaceLogicalNameRegexp).Error("may contain only ASCII letters, digits, '_', '.' and '-'")),
	)
}

// APIExpectedMachineInterfaceIdentifier identifies an Expected Machine
// interface. Exactly one of MacAddress or Astra is set.
type APIExpectedMachineInterfaceIdentifier struct {
	// MacAddress identifies the interface by its MAC address
	MacAddress *APIExpectedMachineInterfaceMacAddressIdentifier `json:"macAddress"`
	// Astra identifies an Astra host interface by its Cerebro names
	Astra *APIExpectedMachineInterfaceAstraIdentifier `json:"astra"`
}

// Validate checks that exactly one identity is set and that it is well formed.
func (id APIExpectedMachineInterfaceIdentifier) Validate() error {
	if (id.MacAddress == nil) == (id.Astra == nil) {
		return errors.New("exactly one of macAddress or astra is required")
	}
	return validation.ValidateStruct(&id,
		validation.Field(&id.MacAddress,
			validation.NilOrNotEmpty.Error("MacAddress cannot be empty"),
			validation.Match(expectedMachineInterfaceMACRegexp).Error(validationErrorExpectedMachineInterfaceMAC)),
		validation.Field(&id.Astra),
	)
}

// APIExpectedMachineInterface describes REST-managed interface intent for an
// Expected Machine. Core consumes this shape through ExpectedMachine.host_nics.
type APIExpectedMachineInterface struct {
	// Identifier is how NICo identifies the interface
	Identifier *APIExpectedMachineInterfaceIdentifier `json:"identifier"`
	// MacAddress is deprecated in favor of Identifier.MacAddress. Requests may
	// still use it in place of Identifier, and responses return the interface's
	// MAC address here when it has one.
	MacAddress         *string                                   `json:"macAddress"`
	NicType            *string                                   `json:"nicType"`
	FixedIP            *string                                   `json:"fixedIp"`
	FixedMask          *string                                   `json:"fixedMask"`
	FixedGateway       *string                                   `json:"fixedGateway"`
	Primary            *bool                                     `json:"primary"`
	NetworkSegmentType *cdbm.ExpectedInterfaceNetworkSegmentType `json:"networkSegmentType"`
	Role               *cdbm.ExpectedInterfaceRole               `json:"role"`
	IPAllocation       *cdbm.ExpectedInterfaceIPAllocation       `json:"ipAllocation"`
}

// Validate checks the interface fields REST can forward to Core.
func (i APIExpectedMachineInterface) Validate() error {
	err := validation.ValidateStruct(&i,
		validation.Field(&i.Identifier,
			validation.When(i.MacAddress == nil, validation.Required.Error(validationErrorValueRequired))),
		validation.Field(&i.MacAddress,
			validation.NilOrNotEmpty.Error("MacAddress cannot be empty"),
			validation.When(i.MacAddress != nil,
				validation.Match(expectedMachineInterfaceMACRegexp).Error(validationErrorExpectedMachineInterfaceMAC),
				validation.By(i.validateMacAddress))),
		validation.Field(&i.NicType,
			validation.NilOrNotEmpty.Error("NicType cannot be empty"),
			validation.When(i.NicType != nil,
				validation.Match(util.NotAllWhitespaceRegexp).Error("NicType consists only of whitespace"))),
		validation.Field(&i.FixedIP,
			validation.NilOrNotEmpty.Error("FixedIP cannot be empty"),
			validation.When(i.FixedIP != nil, validation.By(util.ValidateExpectedFixedIPAddress))),
		validation.Field(&i.FixedGateway, validationis.IP),
		validation.Field(&i.NetworkSegmentType, validation.NilOrNotEmpty, validation.In(
			cdbm.ExpectedInterfaceNetworkSegmentTypeTenant, cdbm.ExpectedInterfaceNetworkSegmentTypeAdmin,
			cdbm.ExpectedInterfaceNetworkSegmentTypeUnderlay, cdbm.ExpectedInterfaceNetworkSegmentTypeHostInband)),
		validation.Field(&i.Role, validation.NilOrNotEmpty, validation.In(
			cdbm.ExpectedInterfaceRoleUnspecified, cdbm.ExpectedInterfaceRoleHost, cdbm.ExpectedInterfaceRoleDpuOs,
			cdbm.ExpectedInterfaceRoleDpuBmc, cdbm.ExpectedInterfaceRoleHostBmc, cdbm.ExpectedInterfaceRoleDpuLoopback)),
		validation.Field(&i.IPAllocation, validation.NilOrNotEmpty, validation.In(
			cdbm.ExpectedInterfaceIPAllocationUnspecified, cdbm.ExpectedInterfaceIPAllocationDynamic,
			cdbm.ExpectedInterfaceIPAllocationFixed, cdbm.ExpectedInterfaceIPAllocationRetained,
			cdbm.ExpectedInterfaceIPAllocationPreserved)),
	)
	if err != nil {
		return err
	}
	if i.IPAllocation != nil {
		switch *i.IPAllocation {
		case cdbm.ExpectedInterfaceIPAllocationFixed:
			if i.FixedIP == nil {
				return validation.Errors{"fixedIp": errors.New("is required for Fixed allocation")}
			}
		case cdbm.ExpectedInterfaceIPAllocationDynamic, cdbm.ExpectedInterfaceIPAllocationRetained, cdbm.ExpectedInterfaceIPAllocationPreserved:
			if i.FixedIP != nil {
				return validation.Errors{"fixedIp": errors.New("cannot be combined with Dynamic, Retained, or Preserved allocation")}
			}
		}
	}
	if i.Primary != nil && i.Role != nil {
		switch *i.Role {
		case cdbm.ExpectedInterfaceRoleDpuOs, cdbm.ExpectedInterfaceRoleDpuBmc:
			return validation.Errors{"primary": errors.New("must be omitted for DPU interfaces")}
		case cdbm.ExpectedInterfaceRoleHostBmc:
			if *i.Primary {
				return validation.Errors{"primary": errors.New("cannot be true for HostBmc interfaces")}
			}
		}
	}
	return nil
}

// validateMacAddress allows the deprecated MAC alongside Astra names so returned
// interfaces can be submitted unchanged. With a MAC identifier, both MACs must match.
func (i APIExpectedMachineInterface) validateMacAddress(value interface{}) error {
	macAddress, ok := value.(*string)
	if !ok || macAddress == nil || i.Identifier == nil {
		return nil
	}
	if i.Identifier.MacAddress != nil &&
		APIExpectedMachineInterfaceMacAddressIdentifier(*macAddress).ToDBModel() != i.Identifier.MacAddress.ToDBModel() {
		return errors.New("must match identifier.macAddress")
	}
	return nil
}

// ToDBModel converts the public interface shape to its persisted form. Call
// Validate first, so a deprecated macAddress sent beside identifier.macAddress
// names the same MAC.
func (i APIExpectedMachineInterface) ToDBModel() cdbm.ExpectedMachineInterface {
	result := cdbm.ExpectedMachineInterface{
		NicType:            i.NicType,
		FixedIP:            i.FixedIP,
		FixedMask:          i.FixedMask,
		FixedGateway:       i.FixedGateway,
		Primary:            i.Primary,
		NetworkSegmentType: i.NetworkSegmentType,
		Role:               i.Role,
		IPAllocation:       i.IPAllocation,
	}
	macAddress := (*APIExpectedMachineInterfaceMacAddressIdentifier)(i.MacAddress)
	if i.Identifier != nil {
		if i.Identifier.MacAddress != nil {
			macAddress = i.Identifier.MacAddress
		}
		if i.Identifier.Astra != nil {
			result.PhysicalName = cutil.GetPtr(i.Identifier.Astra.PhysicalName)
			result.LogicalName = i.Identifier.Astra.LogicalName
		}
	}
	if macAddress != nil {
		result.MacAddress = cutil.GetPtr(macAddress.ToDBModel())
	}
	return result
}

// NewAPIExpectedMachineInterface converts persisted interface intent to the
// public REST shape.
func NewAPIExpectedMachineInterface(i cdbm.ExpectedMachineInterface) APIExpectedMachineInterface {
	result := APIExpectedMachineInterface{
		MacAddress:         i.MacAddress,
		NicType:            i.NicType,
		FixedIP:            i.FixedIP,
		FixedMask:          i.FixedMask,
		FixedGateway:       i.FixedGateway,
		Primary:            i.Primary,
		NetworkSegmentType: i.NetworkSegmentType,
		Role:               i.Role,
		IPAllocation:       i.IPAllocation,
	}
	// When Core reports both a MAC and Astra names, the MAC stays only in the
	// deprecated field.
	if i.PhysicalName != nil {
		result.Identifier = &APIExpectedMachineInterfaceIdentifier{Astra: &APIExpectedMachineInterfaceAstraIdentifier{
			PhysicalName: *i.PhysicalName,
			LogicalName:  i.LogicalName,
		}}
	} else if i.MacAddress != nil {
		result.Identifier = &APIExpectedMachineInterfaceIdentifier{
			MacAddress: cutil.GetPtr(APIExpectedMachineInterfaceMacAddressIdentifier(*i.MacAddress)),
		}
	}
	return result
}

func expectedMachineInterfacesToDB(interfaces []APIExpectedMachineInterface) []cdbm.ExpectedMachineInterface {
	if interfaces == nil {
		return nil
	}
	result := make([]cdbm.ExpectedMachineInterface, 0, len(interfaces))
	for _, expectedInterface := range interfaces {
		result = append(result, expectedInterface.ToDBModel())
	}
	return result
}

// APIExpectedMachineInterfaces is an ordered list of declarations. Nil preserves
// the list on PATCH. Physical-only lists preserve the stored loopback subset
// unless ReplaceDpuLoopbacks explicitly requests its replacement.
type APIExpectedMachineInterfaces []APIExpectedMachineInterface

// ToDBModelPreservingLoopbacks converts a replacement list for REST storage.
// Nil preserves the entire PATCH list. Supplied loopbacks or replace=true replace
// the loopback subset; otherwise stored loopbacks are retained. Callers must read
// existing under their update lock and forward the original request to Core.
func (interfaces APIExpectedMachineInterfaces) ToDBModelPreservingLoopbacks(existing []cdbm.ExpectedMachineInterface, replace bool) []cdbm.ExpectedMachineInterface {
	result := expectedMachineInterfacesToDB(interfaces)
	if result == nil {
		return nil
	}
	for index := range result {
		incoming := &result[index]
		// Core recognizes an omitted loopback role only for an unchanged MAC
		// and address, including equivalent textual IP and MAC spellings.
		if incoming.Role == nil && incoming.MacAddress != nil && incoming.FixedIP != nil {
			address, err := netip.ParseAddr(*incoming.FixedIP)
			if err != nil {
				continue
			}
			for _, stored := range existing {
				if stored.Role == nil || *stored.Role != cdbm.ExpectedInterfaceRoleDpuLoopback || stored.MacAddress == nil || stored.FixedIP == nil {
					continue
				}
				storedAddress, err := netip.ParseAddr(*stored.FixedIP)
				if err != nil || address != storedAddress || *incoming.MacAddress != APIExpectedMachineInterfaceMacAddressIdentifier(*stored.MacAddress).ToDBModel() {
					continue
				}
				incoming.Role = cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuLoopback)
				if incoming.Primary != nil && !*incoming.Primary {
					incoming.Primary = nil
				}
				if incoming.IPAllocation == nil {
					incoming.IPAllocation = stored.IPAllocation
				}
				break
			}
		}
		if incoming.Role != nil && *incoming.Role == cdbm.ExpectedInterfaceRoleDpuLoopback {
			replace = true
		}
	}
	if !replace {
		for _, stored := range existing {
			if stored.Role != nil && *stored.Role == cdbm.ExpectedInterfaceRoleDpuLoopback {
				result = append(result, stored)
			}
		}
	}
	return result
}

// Validate checks each declaration and the cardinality constraints shared with Core.
// Omitted roles may be inherited on PATCH, so Core validates their resolved values.
func (interfaces APIExpectedMachineInterfaces) Validate() error {
	if err := validation.Validate([]APIExpectedMachineInterface(interfaces), validation.Each()); err != nil {
		return err
	}
	hostBMCs, primaries := 0, 0
	for _, expectedInterface := range interfaces {
		if expectedInterface.Role != nil && *expectedInterface.Role == cdbm.ExpectedInterfaceRoleHostBmc {
			hostBMCs++
		}
		if expectedInterface.Primary != nil && *expectedInterface.Primary {
			primaries++
		}
	}
	if hostBMCs > 1 {
		return errors.New("at most one HostBmc interface may be configured")
	}
	if primaries > 1 {
		return errors.New("at most one interface may set primary to true")
	}
	return nil
}

const (
	// ExpectedMachineMaxBatchItems is the maximum number of ExpectedMachines allowed in a single batch operation
	ExpectedMachineMaxBatchItems = 100
)

// APIHostLifecycleProfile captures per-host lifecycle settings that affect how
// NICo progresses a host through its state machine.
type APIHostLifecycleProfile struct {
	// DisableLockdown, when true, skips locking down the server during host
	// lifecycle management. When omitted, the existing value is preserved.
	DisableLockdown *bool `json:"disableLockdown"`
	// RetainHBNConfigOnBoot records the offline-boot designation and validates
	// management addresses; HBN persistence is configured separately. The host
	// BMC and any DPU BMC/OS declarations need Fixed, Retained, or Preserved.
	// Only an explicit Ignore DPU policy waives the DPU declarations. Preserved
	// DPU management declarations require a MAC, and DHCP-based addresses must
	// be learned before offline boot. Omission preserves the designation on
	// PATCH; create and full replacement default to no designation.
	RetainHBNConfigOnBoot *bool `json:"retainHbnConfigOnBoot"`
}

// ToDBModel converts the API profile into its DB model form. A nil receiver
// maps to the zero-value profile (no setting present).
func (p *APIHostLifecycleProfile) ToDBModel() cdbm.HostLifecycleProfile {
	if p == nil {
		return cdbm.HostLifecycleProfile{}
	}
	return cdbm.HostLifecycleProfile{
		DisableLockdown:       p.DisableLockdown,
		RetainHBNConfigOnBoot: p.RetainHBNConfigOnBoot,
	}
}

// ToDBModelPtr converts the API profile into a DB model pointer, returning nil
// when the update request did not set a meaningful field.
func (p *APIHostLifecycleProfile) ToDBModelPtr() *cdbm.HostLifecycleProfile {
	if p == nil {
		return nil
	}
	v := p.ToDBModel()
	if !v.HasSetFields() {
		return nil
	}
	return &v
}

// NewAPIHostLifecycleProfile builds the API profile from its DB model form,
// returning nil when no setting is present so the field is omitted in responses.
func NewAPIHostLifecycleProfile(p cdbm.HostLifecycleProfile) *APIHostLifecycleProfile {
	if !p.HasSetFields() {
		return nil
	}
	return &APIHostLifecycleProfile{
		DisableLockdown:       p.DisableLockdown,
		RetainHBNConfigOnBoot: p.RetainHBNConfigOnBoot,
	}
}

// APIExpectedMachineRemovalOptions holds the query options for operations that remove Expected Machines.
type APIExpectedMachineRemovalOptions struct {
	AllowDeleteWithActualInventory bool `query:"allowDeleteWithActualInventory"`
}

// APIExpectedMachineCreateRequest is the data structure to capture instance request to create a new ExpectedMachine
type APIExpectedMachineCreateRequest struct {
	// SiteID is the ID of the Site
	SiteID string `json:"siteId"`
	// BmcMacAddress is the MAC address of the expected machine's BMC
	BmcMacAddress string `json:"bmcMacAddress"`
	// BmcUsername is the username of the expected machine's BMC
	DefaultBmcUsername *string `json:"defaultBmcUsername"`
	// DefaultBmcPassword is the password of the expected machine's BMC
	DefaultBmcPassword *string `json:"defaultBmcPassword"`
	// ChassisSerialNumber is the serial number of the expected machine's chassis
	ChassisSerialNumber string `json:"chassisSerialNumber"`
	// FallbackDPUSerialNumbers is the serial numbers of the expected machine's fallback DPUs
	FallbackDPUSerialNumbers []string `json:"fallbackDPUSerialNumbers"`
	// Interfaces are expected host NIC declarations forwarded to Core.
	Interfaces APIExpectedMachineInterfaces `json:"interfaces"`
	// ReplaceDpuLoopbacks explicitly replaces the loopback subset, including
	// clearing it when interfaces contains no loopbacks. True requires a non-null
	// interfaces list. Without supplied loopbacks, omitted, null, or false
	// preserves the stored loopback subset.
	ReplaceDpuLoopbacks *bool `json:"replaceDpuLoopbacks"`
	// SkuId is the optional UUID for an SKU
	SkuID *string `json:"skuId"`
	// RackID is the optional rack identifier
	RackID *string `json:"rackId"`
	// BmcIpAddress is the optional BMC IP address of the expected machine
	BmcIpAddress *string `json:"bmcIpAddress"`
	// BmcIpAllocation optionally sets the Host BMC policy without declaring a HostBmc interface.
	// Only Auto or Fixed can accompany a nonempty BmcIpAddress.
	BmcIpAllocation *cdbm.ExpectedMachineBmcIPAllocation `json:"bmcIpAllocation"`
	// Name is the optional name of the expected machine
	Name *string `json:"name"`
	// Manufacturer is the optional manufacturer of the expected machine
	Manufacturer *string `json:"manufacturer"`
	// Model is the optional model of the expected machine
	Model *string `json:"model"`
	// Description is the optional description of the expected machine
	Description *string `json:"description"`
	// ServerName is the optional server name advertised to switches via LLDP
	ServerName *string `json:"serverName"`
	// SlotID is the optional slot identifier
	SlotID *int32 `json:"slotId"`
	// TrayIdx is the optional tray index
	TrayIdx *int32 `json:"trayIdx"`
	// HostID is the optional host identifier
	HostID *int32 `json:"hostId"`
	// IsDpfEnabled marks whether this host is eligible for DPF-based provisioning
	IsDpfEnabled *bool `json:"isDpfEnabled"`
	// DpuPolicy selects how NICo treats DPU hardware for this host (Inherit, Nic, Ignore)
	DpuPolicy *cdbm.ExpectedMachineDpuPolicy `json:"dpuPolicy"`
	// RetainBmcCredentials, when true, makes Site Explorer keep the BMC's
	// factory-default credentials instead of rotating them. Omission or null
	// stores false, the same as omitting --bmc-retain-credentials from nico-admin-cli.
	RetainBmcCredentials *bool `json:"retainBmcCredentials"`
	// Labels is the labels of the expected machine
	Labels map[string]string `json:"labels"`
	// HostLifecycleProfile is the optional per-host lifecycle profile
	HostLifecycleProfile *APIHostLifecycleProfile `json:"hostLifecycleProfile"`
}

// InterfacesToDBModel converts the request's interface collection while
// preserving its order.
func (emcr *APIExpectedMachineCreateRequest) InterfacesToDBModel() []cdbm.ExpectedMachineInterface {
	return expectedMachineInterfacesToDB(emcr.Interfaces)
}

// Validate checks a new machine, which has no previous Host BMC policy or address.
func (emcr *APIExpectedMachineCreateRequest) Validate() error {
	return emcr.validate(false)
}

func (emcr *APIExpectedMachineCreateRequest) validate(isReplaceAll bool) error {
	hasBmcIPAddress := emcr.BmcIpAddress != nil && *emcr.BmcIpAddress != ""
	err := validation.ValidateStruct(emcr,
		validation.Field(&emcr.Interfaces,
			validation.When(emcr.ReplaceDpuLoopbacks != nil && *emcr.ReplaceDpuLoopbacks,
				validation.NotNil.Error("must be non-null when replaceDpuLoopbacks is true"))),
		validation.Field(&emcr.SiteID,
			validation.When(emcr.SiteID != "", validationis.UUID.Error(validationErrorInvalidUUID))),
		validation.Field(&emcr.BmcMacAddress,
			validation.Required.Error(validationErrorValueRequired),
			validationis.MAC),
		validation.Field(&emcr.DefaultBmcUsername,
			validation.RuneLength(0, 255).Error("BMC username must be 255 characters or less")),
		validation.Field(&emcr.DefaultBmcPassword,
			validation.RuneLength(0, 255).Error("BMC password must be 255 characters or less")),
		validation.Field(&emcr.ChassisSerialNumber,
			validation.Required.Error(validationErrorValueRequired),
			validation.Match(util.NotAllWhitespaceRegexp).Error("Chassis serial number consists only of whitespace"),
			validation.RuneLength(1, 32).Error("Chassis serial number must be 32 characters or less")),
		validation.Field(&emcr.SkuID,
			validation.NilOrNotEmpty.Error("SkuID cannot be empty")),
		validation.Field(&emcr.RackID,
			validation.NilOrNotEmpty.Error("RackID cannot be empty")),
		validation.Field(&emcr.BmcIpAddress,
			validation.NilOrNotEmpty.Error("BmcIpAddress cannot be empty"),
			validation.When(hasBmcIPAddress,
				validation.By(util.ValidateExpectedBmcIPAddress))),
		validation.Field(&emcr.BmcIpAllocation,
			validation.NilOrNotEmpty,
			validation.In(cdbm.ExpectedMachineBmcIPAllocationAuto, cdbm.ExpectedMachineBmcIPAllocationDynamic,
				cdbm.ExpectedMachineBmcIPAllocationFixed, cdbm.ExpectedMachineBmcIPAllocationRetained,
				cdbm.ExpectedMachineBmcIPAllocationPreserved),
			validation.When(hasBmcIPAddress, validation.In(cdbm.ExpectedMachineBmcIPAllocationAuto,
				cdbm.ExpectedMachineBmcIPAllocationFixed).Error("must be Auto or Fixed when bmcIpAddress is set")),
			validation.When(!isReplaceAll && !hasBmcIPAddress, validation.By(emcr.validateFixedBmcAddress))),
		validation.Field(&emcr.Name,
			validation.NilOrNotEmpty.Error("Name cannot be empty")),
		validation.Field(&emcr.Manufacturer,
			validation.NilOrNotEmpty.Error("Manufacturer cannot be empty")),
		validation.Field(&emcr.Model,
			validation.NilOrNotEmpty.Error("Model cannot be empty")),
		validation.Field(&emcr.Description,
			validation.NilOrNotEmpty.Error("Description cannot be empty")),
		validation.Field(&emcr.ServerName,
			validation.NilOrNotEmpty.Error("ServerName cannot be empty")),
		validation.Field(&emcr.DpuPolicy,
			validation.NilOrNotEmpty.Error(validationErrorExpectedMachineDpuPolicy),
			validation.In(expectedMachineDpuPolicies...).Error(validationErrorExpectedMachineDpuPolicy)),
	)

	if err != nil {
		return err
	}

	if err := util.ValidateLabels(emcr.Labels); err != nil {
		return err
	}

	return nil
}

func (emcr *APIExpectedMachineCreateRequest) validateFixedBmcAddress(value interface{}) error {
	policy, ok := value.(*cdbm.ExpectedMachineBmcIPAllocation)
	if !ok || policy == nil || *policy != cdbm.ExpectedMachineBmcIPAllocationFixed {
		return nil
	}
	for _, iface := range emcr.Interfaces {
		if iface.Role != nil && *iface.Role == cdbm.ExpectedInterfaceRoleHostBmc && iface.FixedIP != nil {
			return nil
		}
	}
	return errors.New("requires bmcIpAddress or fixedIp on a HostBmc interface for Fixed allocation")
}

// APIExpectedMachineUpdateRequest captures a PATCH. HostBmc policies are set through Interfaces.
type APIExpectedMachineUpdateRequest struct {
	// ID is required and non-null for batch updates. For a single PATCH, it
	// can be omitted or null; a supplied string must match the path UUID in
	// lowercase hyphenated form. Empty strings are invalid for both.
	ID *string `json:"id"`
	// BmcMacAddress may reassert the ExpectedMachine's current BMC MAC, but
	// cannot change it after creation.
	BmcMacAddress *string `json:"bmcMacAddress"`
	// BmcUsername is the username of the expected machine's BMC
	DefaultBmcUsername *string `json:"defaultBmcUsername"`
	// DefaultBmcPassword is the password of the expected machine's BMC
	DefaultBmcPassword *string `json:"defaultBmcPassword"`
	// ChassisSerialNumber is the serial number of the expected machine's chassis
	ChassisSerialNumber *string `json:"chassisSerialNumber"`
	// FallbackDPUSerialNumbers is the serial numbers of the expected machine's fallback DPUs
	FallbackDPUSerialNumbers []string `json:"fallbackDPUSerialNumbers"`
	// Interfaces replaces physical declarations when non-nil. Omitted or null
	// preserves the list; loopbacks require supplied loopback declarations or
	// ReplaceDpuLoopbacks to replace their subset.
	Interfaces APIExpectedMachineInterfaces `json:"interfaces"`
	// ReplaceDpuLoopbacks explicitly replaces the loopback subset, including
	// clearing it when interfaces contains no loopbacks. True requires a non-null
	// interfaces list. Without supplied loopbacks, omitted, null, or false
	// preserves the stored loopback subset.
	ReplaceDpuLoopbacks *bool `json:"replaceDpuLoopbacks"`
	// SkuId is the optional UUID for an SKU
	SkuID *string `json:"skuId"`
	// RackID is the optional rack identifier
	RackID *string `json:"rackId"`
	// BmcIpAddress selects Auto when nonempty. An empty string requests an
	// address clear without resetting the policy; Core rejects the clear if
	// the resulting policy still requires an address. Nil leaves this field unselected.
	BmcIpAddress *string `json:"bmcIpAddress"`
	// Keep the raw value so Validate can reject a supplied policy, including JSON null.
	UnsupportedBmcIpAllocation json.RawMessage `json:"bmcIpAllocation,omitempty"`
	// Name is the optional name of the expected machine
	Name *string `json:"name"`
	// Manufacturer is the optional manufacturer of the expected machine
	Manufacturer *string `json:"manufacturer"`
	// Model is the optional model of the expected machine
	Model *string `json:"model"`
	// Description is the optional description of the expected machine
	Description *string `json:"description"`
	// ServerName is advertised via LLDP. Empty clears it; omission or null preserves it.
	ServerName *string `json:"serverName"`
	// SlotID is the optional slot identifier
	SlotID *int32 `json:"slotId"`
	// TrayIdx is the optional tray index
	TrayIdx *int32 `json:"trayIdx"`
	// HostID is the optional host identifier
	HostID *int32 `json:"hostId"`
	// IsDpfEnabled marks whether this host is eligible for DPF-based provisioning
	IsDpfEnabled *bool `json:"isDpfEnabled"`
	// DpuPolicy selects how NICo treats DPU hardware for this host (Inherit, Nic, Ignore)
	DpuPolicy *cdbm.ExpectedMachineDpuPolicy `json:"dpuPolicy"`
	// RetainBmcCredentials, when non-nil, replaces whether Site Explorer keeps
	// the BMC's factory-default credentials. Changing it does not rotate or
	// restore stored credentials; a later BMC factory reset uses the new value.
	RetainBmcCredentials *bool `json:"retainBmcCredentials"`
	// Labels is the labels of the expected machine
	Labels map[string]string `json:"labels"`
	// HostLifecycleProfile is the optional per-host lifecycle profile
	HostLifecycleProfile *APIHostLifecycleProfile `json:"hostLifecycleProfile"`
}

// InterfacesToDBModel converts the update collection and preserves nil versus
// an explicit empty list for PATCH semantics.
func (emur *APIExpectedMachineUpdateRequest) InterfacesToDBModel() []cdbm.ExpectedMachineInterface {
	return expectedMachineInterfacesToDB(emur.Interfaces)
}

// Validate ensure the values passed in request are acceptable
func (emur *APIExpectedMachineUpdateRequest) Validate() error {
	if emur.ID != nil {
		if *emur.ID == "" {
			return validation.Errors{
				"id": errors.New("ID cannot be empty"),
			}
		}
		if _, err := uuid.Parse(*emur.ID); err != nil {
			return validation.Errors{
				"id": errors.New("ID must be a valid UUID"),
			}
		}
	}

	err := validation.ValidateStruct(emur,
		validation.Field(&emur.Interfaces,
			validation.When(emur.ReplaceDpuLoopbacks != nil && *emur.ReplaceDpuLoopbacks,
				validation.NotNil.Error("must be non-null when replaceDpuLoopbacks is true"))),
		validation.Field(&emur.BmcMacAddress,
			validation.NilOrNotEmpty.Error("BmcMacAddress cannot be empty"),
			validation.When(emur.BmcMacAddress != nil && *emur.BmcMacAddress != "",
				validationis.MAC)),
		validation.Field(&emur.DefaultBmcUsername,
			validation.NilOrNotEmpty.Error("BMC Username cannot be empty"),
			validation.When(emur.DefaultBmcUsername != nil && *emur.DefaultBmcUsername != "",
				validation.Match(util.NotAllWhitespaceRegexp).Error("BMC Username consists only of whitespace")),
			validation.RuneLength(1, 255).Error("BMC Username must be 1-255 characters")),
		validation.Field(&emur.DefaultBmcPassword,
			validation.NilOrNotEmpty.Error("BMC Password cannot be empty"),
			validation.When(emur.DefaultBmcPassword != nil && *emur.DefaultBmcPassword != "",
				validation.Match(util.NotAllWhitespaceRegexp).Error("BMC Password consists only of whitespace")),
			validation.RuneLength(1, 255).Error("BMC Password must be 1-255 characters")),
		validation.Field(&emur.ChassisSerialNumber,
			validation.NilOrNotEmpty.Error("Chassis Serial Number cannot be empty"),
			validation.When(emur.ChassisSerialNumber != nil && *emur.ChassisSerialNumber != "",
				validation.Match(util.NotAllWhitespaceRegexp).Error("Chassis Serial Number consists only of whitespace")),
			validation.RuneLength(1, 32).Error("Chassis Serial Number must be 1-32 characters")),
		validation.Field(&emur.SkuID,
			validation.NilOrNotEmpty.Error("SkuID cannot be empty")),
		validation.Field(&emur.RackID,
			validation.NilOrNotEmpty.Error("RackID cannot be empty")),
		validation.Field(&emur.BmcIpAddress,
			validation.When(emur.BmcIpAddress != nil && *emur.BmcIpAddress != "",
				validation.By(util.ValidateExpectedBmcIPAddress))),
		validation.Field(&emur.UnsupportedBmcIpAllocation,
			validation.Empty.Error("not supported in PATCH; set ipAllocation on the HostBmc entry in interfaces")),
		validation.Field(&emur.Name,
			validation.NilOrNotEmpty.Error("Name cannot be empty")),
		validation.Field(&emur.Manufacturer,
			validation.NilOrNotEmpty.Error("Manufacturer cannot be empty")),
		validation.Field(&emur.Model,
			validation.NilOrNotEmpty.Error("Model cannot be empty")),
		validation.Field(&emur.Description,
			validation.NilOrNotEmpty.Error("Description cannot be empty")),
		validation.Field(&emur.DpuPolicy,
			validation.NilOrNotEmpty.Error(validationErrorExpectedMachineDpuPolicy),
			validation.In(expectedMachineDpuPolicies...).Error(validationErrorExpectedMachineDpuPolicy)),
	)

	if err != nil {
		return err
	}

	if err := util.ValidateLabels(emur.Labels); err != nil {
		return err
	}

	return nil
}

// ToProto builds the Core patch from the updated cloud row and the fields
// selected by this request. Call Validate before conversion and pass the
// updated cloud row so derived metadata labels include its retained values.
// Explicit zero and empty values remain updates.
func (emur *APIExpectedMachineUpdateRequest) ToProto(entity *cdbm.ExpectedMachine) *corev1.PatchExpectedMachineRequest {
	resource := entity.ToProto(cdbm.ExpectedMachineCredentials{
		Username: emur.DefaultBmcUsername,
		Password: emur.DefaultBmcPassword,
	})

	// The DB row may still hold an address this PATCH omitted. Core needs
	// the request value so nil preserves its reservation and "" clears it.
	resource.BmcIpAddress = emur.BmcIpAddress
	// A selected server_name without a value tells Core to remove the name.
	if emur.ServerName != nil {
		resource.ServerName = cutil.GetPtrIfNotZero(*emur.ServerName)
	}
	if emur.RetainBmcCredentials != nil {
		resource.BmcRetainCredentials = emur.RetainBmcCredentials
	}
	if emur.DpuPolicy != nil {
		resource.DpuMode = cutil.GetPtr(emur.DpuPolicy.ToProto())
	}
	if emur.Interfaces != nil {
		resource.ReplaceDpuLoopbacks = emur.ReplaceDpuLoopbacks != nil && *emur.ReplaceDpuLoopbacks
		resource.HostNics = make([]*corev1.ExpectedHostNic, 0, len(emur.Interfaces))
		for _, expectedInterface := range emur.Interfaces {
			resource.HostNics = append(resource.HostNics, expectedInterface.ToDBModel().ToProto())
		}
	}
	setBmcIP := emur.BmcIpAddress != nil && *emur.BmcIpAddress != ""
	// PATCH selects the BMC policy only when a supplied address requests Auto.
	// The cached policy is inventory, not an independent PATCH input.
	resource.BmcIpAllocation = nil
	if setBmcIP {
		resource.BmcIpAllocation = corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO.Enum()
	}
	return &corev1.PatchExpectedMachineRequest{
		ExpectedMachine: resource,
		UpdateMask: util.ExpectedComponentUpdateMask(
			util.ExpectedComponentUpdateField{Path: "bmc_username", Present: emur.DefaultBmcUsername != nil},
			util.ExpectedComponentUpdateField{Path: "bmc_password", Present: emur.DefaultBmcPassword != nil},
			util.ExpectedComponentUpdateField{Path: "bmc_ip_address", Present: emur.BmcIpAddress != nil},
			util.ExpectedComponentUpdateField{Path: "bmc_ip_allocation", Present: setBmcIP},
			util.ExpectedComponentUpdateField{Path: "rack_id", Present: emur.RackID != nil},
			util.ExpectedComponentUpdateField{Path: "metadata.name", Present: emur.Name != nil},
			util.ExpectedComponentUpdateField{Path: "metadata.description", Present: emur.Description != nil},
			util.ExpectedComponentUpdateField{Path: "metadata.labels", Present: emur.Labels != nil || emur.Manufacturer != nil || emur.Model != nil || emur.SlotID != nil || emur.TrayIdx != nil || emur.HostID != nil},
			util.ExpectedComponentUpdateField{Path: "chassis_serial_number", Present: emur.ChassisSerialNumber != nil},
			util.ExpectedComponentUpdateField{Path: "fallback_dpu_serial_numbers", Present: emur.FallbackDPUSerialNumbers != nil},
			util.ExpectedComponentUpdateField{Path: "host_nics", Present: emur.Interfaces != nil},
			util.ExpectedComponentUpdateField{Path: "sku_id", Present: emur.SkuID != nil},
			util.ExpectedComponentUpdateField{Path: "server_name", Present: emur.ServerName != nil},
			util.ExpectedComponentUpdateField{Path: "is_dpf_enabled", Present: emur.IsDpfEnabled != nil},
			util.ExpectedComponentUpdateField{Path: "dpu_mode", Present: emur.DpuPolicy != nil},
			util.ExpectedComponentUpdateField{Path: "bmc_retain_credentials", Present: emur.RetainBmcCredentials != nil},
			util.ExpectedComponentUpdateField{Path: "host_lifecycle_profile.disable_lockdown", Present: emur.HostLifecycleProfile != nil && emur.HostLifecycleProfile.DisableLockdown != nil},
			util.ExpectedComponentUpdateField{Path: "host_lifecycle_profile.retain_hbn_config_on_boot", Present: emur.HostLifecycleProfile != nil && emur.HostLifecycleProfile.RetainHBNConfigOnBoot != nil},
		),
	}
}

// APIExpectedMachine is the data structure to capture API representation of an ExpectedMachine
type APIExpectedMachine struct {
	// ID is the ID of this Expected Machine
	ID uuid.UUID `json:"id"`
	// BmcMacAddress is the MAC address of the expected machine's BMC
	BmcMacAddress string `json:"bmcMacAddress"`
	// SiteID is the ID of the site this machine belongs to
	SiteID uuid.UUID `json:"siteId"`
	// Site is the site information
	Site *APISiteSummary `json:"site,omitempty"`
	// ChassisSerialNumber is the serial number of the expected machine's chassis
	ChassisSerialNumber string `json:"chassisSerialNumber"`
	// FallbackDPUSerialNumbers is the serial numbers of the expected machine's fallback DPUs
	FallbackDPUSerialNumbers []string `json:"fallbackDPUSerialNumbers"`
	// Interfaces are the Expected Machine interface declarations stored by REST.
	Interfaces []APIExpectedMachineInterface `json:"interfaces"`
	// SkuID is the ID of the SKU
	SkuID *string `json:"skuId"`
	// Sku is the SKU information
	Sku *APISku `json:"sku,omitempty"`
	// MachineID is the ID of the Machine associated with this Expected Machine
	MachineID *string `json:"machineId"`
	// Machine is the optional Machine information associated with this Expected Machine
	Machine *APIMachineSummary `json:"machine,omitempty"`
	// RackID is the optional rack identifier
	RackID *string `json:"rackId"`
	// BmcIpAddress is the optional BMC IP address of the expected machine
	BmcIpAddress *string `json:"bmcIpAddress"`
	// BmcIpAllocation is the Host BMC policy recorded by REST, or nil when none is
	// recorded. Inventory sync updates it from Core after writes.
	BmcIpAllocation *cdbm.ExpectedMachineBmcIPAllocation `json:"bmcIpAllocation"`
	// Name is the optional name of the expected machine
	Name *string `json:"name"`
	// Manufacturer is the optional manufacturer of the expected machine
	Manufacturer *string `json:"manufacturer"`
	// Model is the optional model of the expected machine
	Model *string `json:"model"`
	// Description is the optional description of the expected machine
	Description *string `json:"description"`
	// ServerName is the optional server name advertised to switches via LLDP
	ServerName *string `json:"serverName"`
	// SlotID is the optional slot identifier
	SlotID *int32 `json:"slotId"`
	// TrayIdx is the optional tray index
	TrayIdx *int32 `json:"trayIdx"`
	// HostID is the optional host identifier
	HostID *int32 `json:"hostId"`
	// IsDpfEnabled indicates whether this host is eligible for DPF-based provisioning, defaulting to true when unset.
	IsDpfEnabled bool `json:"isDpfEnabled"`
	// DpuPolicy is the effective DPU policy; an unset value shows as Inherit
	DpuPolicy string `json:"dpuPolicy"`
	// RetainBmcCredentials indicates whether Site Explorer keeps the BMC's factory-default credentials
	RetainBmcCredentials bool `json:"retainBmcCredentials"`
	// Labels is the labels of the expected machine
	Labels APILabels `json:"labels"`
	// HostLifecycleProfile is the optional per-host lifecycle profile
	HostLifecycleProfile *APIHostLifecycleProfile `json:"hostLifecycleProfile,omitempty"`
	// Created indicates the ISO datetime string for when the ExpectedMachine was created
	Created time.Time `json:"created"`
	// Updated indicates the ISO datetime string for when the ExpectedMachine was last updated
	Updated time.Time `json:"updated"`
}

// NewAPIExpectedMachine accepts a DB layer ExpectedMachine object and returns an API object
func NewAPIExpectedMachine(dibp *cdbm.ExpectedMachine) *APIExpectedMachine {
	fallbackDPUSerialNumbers := make([]string, len(dibp.FallbackDpuSerialNumbers))
	copy(fallbackDPUSerialNumbers, dibp.FallbackDpuSerialNumbers)

	interfaces := make([]APIExpectedMachineInterface, 0, len(dibp.Interfaces))
	for _, expectedInterface := range dibp.Interfaces {
		interfaces = append(interfaces, NewAPIExpectedMachineInterface(expectedInterface))
	}
	apiem := &APIExpectedMachine{
		ID:                       dibp.ID,
		BmcMacAddress:            dibp.BmcMacAddress,
		SiteID:                   dibp.SiteID,
		ChassisSerialNumber:      dibp.ChassisSerialNumber,
		FallbackDPUSerialNumbers: fallbackDPUSerialNumbers,
		Interfaces:               interfaces,
		SkuID:                    dibp.SkuID,
		MachineID:                dibp.MachineID,
		RackID:                   dibp.RackID,
		BmcIpAddress:             dibp.BmcIpAddress,
		BmcIpAllocation:          dibp.BmcIpAllocation,
		Name:                     dibp.Name,
		Manufacturer:             dibp.Manufacturer,
		Model:                    dibp.Model,
		Description:              dibp.Description,
		ServerName:               dibp.ServerName,
		SlotID:                   dibp.SlotID,
		TrayIdx:                  dibp.TrayIdx,
		HostID:                   dibp.HostID,
		IsDpfEnabled:             dibp.IsDpfEnabled == nil || *dibp.IsDpfEnabled,
		DpuPolicy:                string(dibp.EffectiveDpuPolicy()),
		RetainBmcCredentials:     dibp.RetainsBmcCredentials(),
		Labels:                   APILabels(dibp.Labels),
		HostLifecycleProfile:     NewAPIHostLifecycleProfile(dibp.HostLifecycleProfile),
		Created:                  dibp.Created,
		Updated:                  dibp.Updated,
	}

	// Expand Site details if available
	if dibp.Site != nil {
		apiem.Site = NewAPISiteSummary(dibp.Site)
	}

	// Expand SKU details if available
	if dibp.Sku != nil {
		sku := NewAPISku(dibp.Sku)
		apiem.Sku = sku
	}

	// Expand Machine details if available
	if dibp.Machine != nil {
		machine := NewAPIMachineSummary(dibp.Machine)
		apiem.Machine = machine
	}

	return apiem
}
