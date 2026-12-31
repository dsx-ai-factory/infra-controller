// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"slices"
	"strconv"
	"strings"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
)

// GeneratedResourceDescriptor describes how an OpenAPI parameter can be
// resolved to a selectable API resource. FreeFormReason is set only for a
// reviewed parameter that has no usable list surface.
type GeneratedResourceDescriptor struct {
	ResourceType       string
	ParentParameter    string
	ScopeParameter     string
	FreeFormReason     string
	RegisteredSiteOnly bool
	// AllowMAC preserves an explicit hardware address before inventory has an ID.
	AllowMAC bool
	// AllowUnlistedID gives an exact listed rack ID precedence. If the
	// typed ID is unlisted, firmware can still use it or a rack matched by name.
	AllowUnlistedID bool
}

// CanonicalGeneratedResourceType derives the resolver key for an OpenAPI
// parameter. It also normalizes acronym spellings and numbered VPC fields to
// the resource keys registered by Session.
func CanonicalGeneratedResourceType(commandName, parameter string) string {
	base := strings.TrimSpace(parameter)
	lower := strings.ToLower(base)
	switch {
	case strings.HasSuffix(lower, "ids"):
		base = base[:len(base)-3]
	case strings.HasSuffix(lower, "id"):
		base = base[:len(base)-2]
	}
	if strings.EqualFold(base, "") || strings.EqualFold(base, "id") {
		base, _, _ = strings.Cut(commandName, " ")
	}

	resourceType := camelToKebab(base)
	switch resourceType {
	case "account":
		return "tenant-account"
	case "audit-entry":
		return "audit"
	case "infini-band-partition":
		return "infiniband-partition"
	case "nv-link-logical-partition":
		return "nvlink-logical-partition"
	case "spectrum-x-partition":
		return "spectrumx-partition"
	case "component":
		return "tray-component"
	case "run":
		return "task-run"
	case "vpc1", "vpc2", "secondary-vpc", "service-vpc":
		return "vpc"
	default:
		return resourceType
	}
}

// GeneratedPathResourceDescriptor derives the resource selector and any
// parent/scope value that must be resolved before it can be listed.
func GeneratedPathResourceDescriptor(commandName, parameter string) GeneratedResourceDescriptor {
	descriptor := GeneratedResourceDescriptor{
		ResourceType: CanonicalGeneratedResourceType(commandName, parameter),
	}

	switch {
	case commandName == "site routing-profile-definition get" && parameter == "profileName":
		descriptor.ResourceType = "site-routing-profile-definition"
		descriptor.ScopeParameter = "siteId"
	case commandName == "rack firmware-state get" && parameter == "id":
		descriptor.AllowUnlistedID = true
	case (commandName == "tray firmware-state get" || commandName == "tray power-state get") && parameter == "id":
		descriptor.AllowMAC = true
	case commandName == "allocation constraint update" && strings.EqualFold(parameter, "allocationConstraintId"):
		descriptor.ResourceType = "allocation-constraint"
		descriptor.ParentParameter = "allocationId"
	case strings.HasPrefix(commandName, "dpu-extension-service version ") && strings.EqualFold(parameter, "version"):
		descriptor.ResourceType = "dpu-extension-service-version"
		descriptor.ParentParameter = "dpuExtensionServiceId"
	case commandName == "machine health-report delete" && strings.EqualFold(parameter, "source"):
		descriptor.ResourceType = "health-report-source"
		descriptor.ParentParameter = "machineId"
	case (commandName == "rack health-report delete" || commandName == "tray health-report delete") && strings.EqualFold(parameter, "source"):
		descriptor.FreeFormReason = "health report source discovery requires siteId and, for Tray, type query values, which are collected after path parameters; enter the source returned by the corresponding health-report list command"
	case strings.HasPrefix(commandName, "attestation profile ") && parameter == "hardwareClass":
		descriptor.FreeFormReason = "attestation profiles are listed per Site, and siteId is collected after path parameters; enter the hardware class, or any, shown by attestation profile list"
	case strings.HasPrefix(commandName, "attestation job ") && parameter == "jobId":
		descriptor.FreeFormReason = "attestation jobs are listed per Site, and siteId is collected after path parameters; enter the job ID shown by attestation job list or machine attestation trigger"
	case commandName == "instance-type machine-association delete" && strings.EqualFold(parameter, "machineAssociationId"):
		descriptor.ResourceType = "instance-type-machine"
		descriptor.ParentParameter = "instanceTypeId"
	case commandName == "machine label-values list" && parameter == "key":
		descriptor.ResourceType = "machine-label-key"
	case commandName == "expected-machine label-values list" && parameter == "key":
		descriptor.ResourceType = "expected-machine-label-key"
	case strings.HasPrefix(commandName, "machine ") && parameter == "chassisId":
		descriptor.ResourceType = "machine-chassis"
		descriptor.ParentParameter = "machineId"
	case commandName == "network-segment bind" && parameter == "vpcId":
		descriptor.FreeFormReason = "only a Tenant Admin can list or read VPCs, while binding needs a Provider Admin; enter the VPC ID"
	case strings.HasPrefix(commandName, "network-segment ") && parameter == "networkSegmentId":
		descriptor.ResourceType = "network-segment"
		descriptor.ParentParameter = "vpcId"
	}

	if descriptor.ResourceType == "rule" || descriptor.ResourceType == "task-run" || descriptor.ResourceType == "domain" || descriptor.ResourceType == "dpu-machine" {
		descriptor.ScopeParameter = "siteId"
	}
	if descriptor.ResourceType == "task" {
		descriptor.FreeFormReason = "task IDs come from prior lifecycle actions; no site-wide task list API exists"
	}
	if descriptor.ResourceType == "dns-domain" {
		descriptor.FreeFormReason = "DNS Domain names are not unique, so a name cannot select one; enter the ID returned by dns-domain list"
	}
	if strings.HasPrefix(commandName, "measured-boot") && strings.EqualFold(parameter, "id") {
		descriptor.FreeFormReason = "measured-boot approvals and their selected machine or profile IDs share this parameter; enter the ID that matches --selector"
	}
	return descriptor
}

// ResolveGeneratedResource resolves a supplied name or ID. An empty value uses
// the inventory picker. A typed firmware selector can also open a picker when
// an unlisted ID matches a rack's display name.
// supported reports whether the parameter has a resolver or a literal fallback.
func (s *Session) ResolveGeneratedResource(
	ctx context.Context,
	descriptor GeneratedResourceDescriptor,
	resolvedValues map[string]string,
	label string,
	value string,
) (item *NamedItem, supported bool, err error) {
	if s == nil {
		return nil, false, fmt.Errorf("interactive session is required")
	}
	if value != "" {
		if descriptor.AllowUnlistedID {
			item, err = s.resolveRackFirmwareSelector(ctx, descriptor, value)
			return item, true, err
		}
		if descriptor.AllowMAC {
			_, parseErr := net.ParseMAC(value)
			if parseErr == nil {
				return &NamedItem{ID: value}, true, nil
			}
		}
		switch descriptor.ResourceType {
		case "machine-label-key", "expected-machine-label-key", "machine-chassis":
			// Explicit keys and chassis IDs don't depend on discovery and
			// must retain their exact spelling for the API.
			return &NamedItem{Name: value, ID: value}, true, nil
		}
	}
	items, supported, err := s.GeneratedResourceItems(ctx, descriptor, resolvedValues)
	if err != nil || !supported {
		return nil, supported, err
	}

	matches := matchingGeneratedResourceItems(descriptor, items, value)
	if len(matches) == 0 && descriptor.lookupValue(value) == "" {
		if s.Resolver == nil {
			return nil, true, fmt.Errorf("interactive resolver is required to select %s", descriptor.ResourceType)
		}
		item, err = s.Resolver.SelectFromItems(label, items)
		return item, true, err
	}
	if len(matches) > 1 {
		return nil, true, fmt.Errorf(
			"ambiguous %s %q matches %d resources; use an exact ID",
			descriptor.ResourceType,
			value,
			len(matches),
		)
	}
	if len(matches) == 1 {
		fmt.Printf("%s %s %s\n", Bold(label+":"), Green(matches[0].Name), Dim("(matched)"))
		return &matches[0], true, nil
	}
	return nil, true, fmt.Errorf("no %s matching %q found", descriptor.ResourceType, value)
}

// resolveRackFirmwareSelector keeps a literal ID usable when rack discovery
// fails and lets the operator choose among any matching display names.
func (s *Session) resolveRackFirmwareSelector(ctx context.Context, descriptor GeneratedResourceDescriptor, value string) (*NamedItem, error) {
	// The inventory pages share the autocomplete HTTP deadline. The firmware
	// request gets its own context once the operator has chosen a rack.
	lookupCtx, cancel := context.WithTimeout(ctx, autocompleteFetchTimeout)
	items, _, lookupErr := s.GeneratedResourceItems(lookupCtx, descriptor, nil)
	expired := lookupCtx.Err() != nil
	cancel()
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}

	literal := &NamedItem{ID: value}
	if lookupErr != nil || expired {
		fmt.Fprintln(os.Stderr, Dim("Rack inventory is unavailable. Trying the supplied rack ID."))
		return literal, nil
	}
	matches := matchingGeneratedResourceItems(descriptor, items, value)
	if len(matches) == 0 {
		return literal, nil
	}
	if matches[0].ID == value {
		return &matches[0], nil
	}

	choices := []SelectItem{{Label: fmt.Sprintf("Use rack ID %q", value), ID: value}}
	byID := map[string]*NamedItem{value: literal}
	for i := range matches {
		rack := &matches[i]
		if byID[rack.ID] != nil {
			continue
		}
		byID[rack.ID] = rack
		choices = append(choices, SelectItem{Label: fmt.Sprintf("Use rack named %q (ID %q)", rack.Name, rack.ID), ID: rack.ID})
	}
	selected, err := Select("Which rack do you want to look up?", choices)
	if err != nil {
		return nil, err
	}
	return byID[selected.ID], nil
}

// lookupValue preserves whitespace in firmware rack IDs, configured routing
// profiles, and prefix names, where trimming can select a different resource.
func (d GeneratedResourceDescriptor) lookupValue(value string) string {
	if d.AllowUnlistedID || d.ResourceType == "site-routing-profile-definition" ||
		d.ResourceType == "ip-block" || d.ResourceType == "vpc-prefix" {
		return value
	}
	return strings.TrimSpace(value)
}

// matchingGeneratedResourceItems matches value against item IDs, then names.
// Rack IDs take precedence with their original spelling. The firmware read also
// accepts unlisted IDs, so a case-insensitive ID match could select another rack.
// NVLink domains and configured routing profiles use case-sensitive keys.
func matchingGeneratedResourceItems(
	descriptor GeneratedResourceDescriptor,
	items []NamedItem,
	value string,
) []NamedItem {
	if value == "" {
		return nil
	}
	equal := strings.EqualFold
	if descriptor.ResourceType == "domain" || descriptor.ResourceType == "site-routing-profile-definition" {
		equal = func(a, b string) bool { return a == b }
	}
	lookup := descriptor.lookupValue(value)
	var idMatches []NamedItem
	var nameMatches []NamedItem
	for i, item := range items {
		if descriptor.ResourceType == "rack" {
			if item.ID == "" {
				continue
			}
			if item.ID == value {
				return items[i : i+1]
			}
		}
		if lookup == "" {
			continue
		}
		if !descriptor.AllowUnlistedID && equal(item.ID, lookup) {
			idMatches = append(idMatches, item)
		} else if equal(item.Name, lookup) {
			nameMatches = append(nameMatches, item)
		}
	}
	if descriptor.ResourceType == "rack" && value != lookup {
		for _, item := range idMatches {
			if item.ID == lookup {
				return []NamedItem{item}
			}
		}
	}
	if len(idMatches) > 0 {
		return idMatches
	}
	// When the only matching name repeats its rack ID in another case, keep
	// the typed ID's spelling. Multiple names go to the picker for a choice.
	if descriptor.AllowUnlistedID && len(nameMatches) == 1 && nameMatches[0].Name == nameMatches[0].ID {
		return nil
	}
	return nameMatches
}

// GeneratedResourceItems returns selectable items for a generated parameter.
// resolvedValues is keyed by the original OpenAPI parameter names.
func (s *Session) GeneratedResourceItems(
	ctx context.Context,
	descriptor GeneratedResourceDescriptor,
	resolvedValues map[string]string,
) ([]NamedItem, bool, error) {
	if descriptor.RegisteredSiteOnly {
		items, err := registeredSiteItems(s, ctx)
		return items, true, err
	}
	if descriptor.FreeFormReason != "" {
		return nil, false, nil
	}
	switch descriptor.ResourceType {
	case "site-routing-profile-definition":
		siteID := strings.TrimSpace(resolvedValues[descriptor.ScopeParameter])
		if siteID == "" {
			siteID = strings.TrimSpace(s.Scope.SiteID)
		}
		items, err := s.fetchSiteRoutingProfileDefinitionsForSite(ctx, siteID)
		return items, true, err
	case "allocation-constraint":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchAllocationConstraints(ctx, parent)
		return items, true, err
	case "dpu-extension-service-version":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchDPUExtensionServiceVersions(ctx, parent)
		return items, true, err
	case "health-report-source":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchMachineHealthReportSources(ctx, parent)
		return items, true, err
	case "instance-type-machine":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchInstanceTypeMachines(ctx, parent)
		return items, true, err
	case "machine-chassis":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchMachineChassis(ctx, parent)
		return items, true, err
	case "network-segment":
		parent, err := requiredResolvedValue(descriptor, resolvedValues)
		if err != nil {
			return nil, true, err
		}
		items, err := s.fetchBindableNetworkSegments(ctx, parent)
		return items, true, err
	case "rule":
		siteID := strings.TrimSpace(resolvedValues[descriptor.ScopeParameter])
		if siteID == "" {
			siteID = strings.TrimSpace(s.Scope.SiteID)
		}
		if siteID == "" {
			return nil, true, fmt.Errorf("siteId must be resolved before operation rules")
		}
		items, err := s.fetchRulesForSite(ctx, siteID)
		return items, true, err
	case "task-run":
		siteID := strings.TrimSpace(resolvedValues[descriptor.ScopeParameter])
		if siteID == "" {
			siteID = strings.TrimSpace(s.Scope.SiteID)
		}
		if siteID == "" {
			return nil, true, fmt.Errorf("siteId must be resolved before task runs")
		}
		items, err := s.fetchRunsForSite(ctx, siteID)
		return items, true, err
	case "domain":
		siteID := strings.TrimSpace(resolvedValues[descriptor.ScopeParameter])
		if siteID == "" {
			siteID = strings.TrimSpace(s.Scope.SiteID)
		}
		if siteID == "" {
			return nil, true, fmt.Errorf("siteId must be resolved before NVLink domains")
		}
		items, err := s.fetchNVLinkDomainsForSite(ctx, siteID)
		return items, true, err
	case "dpu-machine":
		siteID := strings.TrimSpace(resolvedValues[descriptor.ScopeParameter])
		if siteID == "" {
			siteID = strings.TrimSpace(s.Scope.SiteID)
		}
		if siteID == "" {
			return nil, true, fmt.Errorf("siteId must be resolved before DPU machines")
		}
		items, err := s.fetchDPUMachinesForSite(ctx, siteID)
		return items, true, err
	default:
		if s.Resolver == nil || !s.Resolver.HasFetcher(descriptor.ResourceType) {
			return nil, false, nil
		}
		items, err := s.Resolver.Fetch(ctx, descriptor.ResourceType)
		if descriptor.ResourceType == "rack" {
			// Legacy rows have no rack URL. Leave the cached inventory intact
			// for other commands that display those rows.
			items = slices.DeleteFunc(slices.Clone(items), func(item NamedItem) bool { return item.ID == "" })
		}
		return items, true, err
	}
}

func (s *Session) fetchExpectedRackGroups(ctx context.Context) ([]NamedItem, error) {
	query := map[string]string{}
	if s.Scope.SiteID != "" {
		query["siteId"] = s.Scope.SiteID
	}
	groups, err := s.fetchAll(ctx, apiPath(s, "expected-rack-group"), query)
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, len(groups))
	for i, group := range groups {
		name := strings.TrimSpace(str(group, "name"))
		if name == "" {
			name = str(group, "id")
		}
		items[i] = NamedItem{
			Name: name, ID: str(group, "id"),
			Extra: map[string]string{"siteId": str(group, "siteId")},
			Raw:   group,
		}
	}
	return items, nil
}

func (s *Session) fetchNVLinkDomains(ctx context.Context) ([]NamedItem, error) {
	siteID := strings.TrimSpace(s.Scope.SiteID)
	if siteID == "" {
		return nil, fmt.Errorf("siteId must be resolved before NVLink domains")
	}
	return s.fetchNVLinkDomainsForSite(ctx, siteID)
}

func (s *Session) fetchNVLinkDomainsForSite(ctx context.Context, siteID string) ([]NamedItem, error) {
	domains, err := s.fetchAll(ctx, apiPath(s, "domain/nvlink"), map[string]string{"siteId": siteID})
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, len(domains))
	for i, domain := range domains {
		name := strings.TrimSpace(str(domain, "name"))
		if name == "" {
			name = str(domain, "id")
		}
		items[i] = NamedItem{
			Name: name, ID: str(domain, "id"),
			Extra: map[string]string{"siteId": siteID},
			Raw:   domain,
		}
	}
	return items, nil
}

func (s *Session) fetchSiteRoutingProfileDefinitions(ctx context.Context) ([]NamedItem, error) {
	return s.fetchSiteRoutingProfileDefinitionsForSite(ctx, strings.TrimSpace(s.Scope.SiteID))
}

func (s *Session) fetchSiteRoutingProfileDefinitionsForSite(ctx context.Context, siteID string) ([]NamedItem, error) {
	if siteID == "" {
		return nil, fmt.Errorf("siteId must be resolved before Site routing profile definitions")
	}
	profiles, err := s.fetchAll(ctx, apiPath(s, "site/routing-profile"), map[string]string{"siteId": siteID})
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, len(profiles))
	for i, profile := range profiles {
		name := str(profile, "name")
		items[i] = NamedItem{
			Name:  name,
			ID:    name,
			Extra: map[string]string{"siteId": siteID},
			Raw:   profile,
		}
	}
	return items, nil
}

func requiredResolvedValue(descriptor GeneratedResourceDescriptor, resolvedValues map[string]string) (string, error) {
	value := strings.TrimSpace(resolvedValues[descriptor.ParentParameter])
	if value == "" {
		return "", fmt.Errorf(
			"%s must be resolved before %s",
			descriptor.ParentParameter,
			descriptor.ResourceType,
		)
	}
	return value, nil
}

func (s *Session) fetchDPUMachines(ctx context.Context) ([]NamedItem, error) {
	siteID := strings.TrimSpace(s.Scope.SiteID)
	if siteID == "" {
		return nil, fmt.Errorf("siteId must be resolved before DPU machines")
	}
	return s.fetchDPUMachinesForSite(ctx, siteID)
}

func (s *Session) fetchDPUMachinesForSite(ctx context.Context, siteID string) ([]NamedItem, error) {
	machines, err := s.fetchAll(ctx, apiPath(s, "dpu"), map[string]string{"siteId": siteID})
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, 0, len(machines))
	for _, machine := range machines {
		items = append(items, NamedItem{
			Name: machineDisplayName(machine), ID: str(machine, "id"), Status: str(machine, "state"),
			Labels: extractLabels(machine), Raw: machine,
		})
	}
	return items, nil
}

func (s *Session) fetchSpectrumXPartitions(ctx context.Context) ([]NamedItem, error) {
	tenantID, err := s.getTenantID(ctx)
	if err != nil {
		return nil, err
	}
	query := map[string]string{"tenantId": tenantID}
	if s.Scope.SiteID != "" {
		query["siteId"] = s.Scope.SiteID
	}
	partitions, err := s.fetchAll(ctx, apiPath(s, "spectrumx-partition"), query)
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, 0, len(partitions))
	for _, partition := range partitions {
		if str(partition, "tenantId") != tenantID {
			continue
		}
		items = append(items, NamedItem{
			Name: str(partition, "name"), ID: str(partition, "id"), Status: str(partition, "status"),
			Labels: extractLabels(partition), Raw: partition,
		})
	}
	return items, nil
}

func (s *Session) fetchLabelKeys(ctx context.Context, resourceType string) ([]NamedItem, error) {
	query := map[string]string{"pageSize": "100"}
	if s.Scope.SiteID != "" {
		query["siteId"] = s.Scope.SiteID
	}
	items := make([]NamedItem, 0)
	for page := 1; page <= 1000; page++ {
		query["pageNumber"] = strconv.Itoa(page)
		raw, _, err := s.Client.DoWithContext(ctx, "GET", apiPath(s, resourceType+"/label/key"), nil, query, nil)
		if err != nil {
			return nil, err
		}
		var keys []string
		err = json.Unmarshal(raw, &keys)
		if err != nil {
			return nil, fmt.Errorf("parsing %s label keys: %w", resourceType, err)
		}
		for _, key := range keys {
			items = append(items, NamedItem{Name: key, ID: key})
		}
		if len(keys) < 100 {
			return items, nil
		}
	}
	return nil, fmt.Errorf("%s label keys exceed 1000 pages", resourceType)
}

// fetchBindableNetworkSegments lists the HostInband segments on the VPC's Site,
// the only type that can be bound to a VPC.
func (s *Session) fetchBindableNetworkSegments(ctx context.Context, vpcID string) ([]NamedItem, error) {
	siteID, err := s.bindSiteID(ctx, vpcID)
	if err != nil {
		return nil, err
	}

	segments, err := s.fetchAll(ctx, apiPath(s, "network-segment"), map[string]string{"siteId": siteID, "type": "HostInband"})
	if err != nil {
		return nil, err
	}
	items := make([]NamedItem, len(segments))
	for i, segment := range segments {
		name := strings.TrimSpace(str(segment, "name"))
		if name == "" {
			name = str(segment, "id")
		}
		items[i] = NamedItem{
			Name:   name,
			ID:     str(segment, "id"),
			Status: str(segment, "status"),
			Extra:  map[string]string{"siteId": siteID},
			Raw:    segment,
		}
	}
	return items, nil
}

// bindSiteID returns the VPC's Site. Only a Tenant Admin of the VPC's Tenant can
// read the VPC, while binding needs a Provider Admin, so a 403 falls back to the
// Site in scope.
func (s *Session) bindSiteID(ctx context.Context, vpcID string) (string, error) {
	vpc, err := s.fetchResourceObject(ctx, "vpc/"+url.PathEscape(vpcID))
	var apiErr *appcli.APIError
	if errors.As(err, &apiErr) && apiErr.StatusCode == http.StatusForbidden {
		if s.Scope.SiteID == "" {
			return "", fmt.Errorf("cannot read VPC %s to find its Site; select a Site first: %w", vpcID, err)
		}
		return s.Scope.SiteID, nil
	}
	if err != nil {
		return "", err
	}

	siteID := str(vpc, "siteId")
	if siteID == "" {
		return "", fmt.Errorf("VPC %s has no siteId", vpcID)
	}
	return siteID, nil
}

func (s *Session) fetchMachineChassis(ctx context.Context, machineID string) ([]NamedItem, error) {
	machine, err := s.fetchResourceObject(ctx, "machine/"+url.PathEscape(machineID))
	if err != nil {
		return nil, err
	}
	siteID := str(machine, "siteId")
	if siteID == "" {
		return nil, fmt.Errorf("machine %s has no siteId", machineID)
	}
	endpoints, err := s.fetchAll(ctx, apiPath(s, "site-explorer/endpoint"), map[string]string{"siteId": siteID, "machineId": machineID})
	// REST versions without `machineId` reject the query before listing.
	// The report check below still selects the machine on those servers.
	var apiErr *appcli.APIError
	if errors.As(err, &apiErr) && apiErr.StatusCode == http.StatusBadRequest &&
		apiErr.Message == "Unknown query parameter specified in request: machineId" {
		endpoints, err = s.fetchAll(ctx, apiPath(s, "site-explorer/endpoint"), map[string]string{"siteId": siteID})
	}
	if err != nil {
		return nil, err
	}
	var items []NamedItem
	for _, endpoint := range endpoints {
		report, _ := endpoint["report"].(map[string]interface{})
		if str(report, "machineId") != machineID {
			continue
		}
		rawChassis, _ := report["chassis"].([]interface{})
		for _, raw := range rawChassis {
			chassis, _ := raw.(map[string]interface{})
			id := str(chassis, "id")
			if id == "" {
				continue
			}
			items = append(items, NamedItem{Name: id, ID: id, Raw: chassis})
		}
	}
	return items, nil
}

func (s *Session) fetchAllocationConstraints(ctx context.Context, allocationID string) ([]NamedItem, error) {
	resource, err := s.fetchResourceObject(ctx, "allocation/"+url.PathEscape(allocationID))
	if err != nil {
		return nil, err
	}
	rawConstraints, _ := resource["allocationConstraints"].([]interface{})
	items := make([]NamedItem, 0, len(rawConstraints))
	for _, raw := range rawConstraints {
		constraint, ok := raw.(map[string]interface{})
		if !ok {
			continue
		}
		id := str(constraint, "id")
		if id == "" {
			continue
		}
		resourceType := str(constraint, "resourceType")
		resourceName := ""
		switch resourceType {
		case "InstanceType":
			resourceName = nestedString(constraint, "instanceType", "name")
		case "IPBlock":
			resourceName = nestedString(constraint, "ipBlock", "name")
		}
		if resourceName == "" {
			resourceName = str(constraint, "resourceTypeId")
		}
		name := strings.Trim(strings.Join([]string{resourceType, resourceName}, " / "), " /")
		if name == "" {
			name = id
		}
		items = append(items, NamedItem{
			Name: name, ID: id, Status: str(constraint, "constraintType"),
			Extra: map[string]string{
				"allocationId":   allocationID,
				"resourceType":   resourceType,
				"resourceTypeId": str(constraint, "resourceTypeId"),
			},
			Raw: constraint,
		})
	}
	return items, nil
}

func (s *Session) fetchDPUExtensionServiceVersions(ctx context.Context, serviceID string) ([]NamedItem, error) {
	resource, err := s.fetchResourceObject(ctx, "dpu-extension-service/"+url.PathEscape(serviceID))
	if err != nil {
		return nil, err
	}
	versions := stringSlice(resource["activeVersions"])
	if latest := strings.TrimSpace(str(resource, "version")); latest != "" {
		versions = append([]string{latest}, versions...)
	}
	seen := make(map[string]struct{}, len(versions))
	items := make([]NamedItem, 0, len(versions))
	for _, version := range versions {
		version = strings.TrimSpace(version)
		if version == "" {
			continue
		}
		if _, ok := seen[version]; ok {
			continue
		}
		seen[version] = struct{}{}
		items = append(items, NamedItem{
			Name: version,
			ID:   version,
			Extra: map[string]string{
				"dpuExtensionServiceId": serviceID,
			},
		})
	}
	return items, nil
}

func (s *Session) fetchMachineHealthReportSources(ctx context.Context, machineID string) ([]NamedItem, error) {
	raw, _, err := s.Client.DoWithContext(ctx,
		"GET",
		apiPath(s, "machine/"+url.PathEscape(machineID)+"/health-report"),
		nil,
		nil,
		nil,
	)
	if err != nil {
		return nil, err
	}
	var reports []map[string]interface{}
	if err := json.Unmarshal(raw, &reports); err != nil {
		return nil, fmt.Errorf("parsing machine health reports: %w", err)
	}
	items := make([]NamedItem, 0, len(reports))
	seen := map[string]struct{}{}
	for _, report := range reports {
		source := strings.TrimSpace(str(report, "source"))
		if source == "" {
			continue
		}
		if _, ok := seen[source]; ok {
			continue
		}
		seen[source] = struct{}{}
		items = append(items, NamedItem{
			Name: source, ID: source, Status: str(report, "mode"),
			Extra: map[string]string{"machineId": machineID},
			Raw:   report,
		})
	}
	return items, nil
}

func (s *Session) fetchInstanceTypeMachines(ctx context.Context, instanceTypeID string) ([]NamedItem, error) {
	associations, err := s.fetchAll(ctx,
		apiPath(s, "instance/type/"+url.PathEscape(instanceTypeID)+"/machine"),
		nil,
	)
	if err != nil {
		return nil, err
	}
	machineNames := map[string]string{}
	if s.Resolver != nil {
		if machines, fetchErr := s.Resolver.Fetch(ctx, "machine"); fetchErr == nil {
			for _, machine := range machines {
				machineNames[machine.ID] = machine.Name
			}
		}
	}
	items := make([]NamedItem, 0, len(associations))
	for _, association := range associations {
		machineID := strings.TrimSpace(str(association, "machineId"))
		if machineID == "" {
			continue
		}
		name := strings.TrimSpace(machineNames[machineID])
		if name == "" {
			name = machineID
		}
		items = append(items, NamedItem{
			Name: name,
			ID:   machineID,
			Extra: map[string]string{
				"instanceTypeId": instanceTypeID,
				"associationId":  str(association, "id"),
			},
			Raw: association,
		})
	}
	return items, nil
}

func (s *Session) fetchResourceObject(ctx context.Context, resourcePath string) (map[string]interface{}, error) {
	raw, _, err := s.Client.DoWithContext(ctx, "GET", apiPath(s, resourcePath), nil, nil, nil)
	if err != nil {
		return nil, err
	}
	var resource map[string]interface{}
	if err := json.Unmarshal(raw, &resource); err != nil {
		return nil, fmt.Errorf("parsing resource response: %w", err)
	}
	return resource, nil
}

func nestedString(resource map[string]interface{}, objectKey, valueKey string) string {
	nested, ok := resource[objectKey].(map[string]interface{})
	if !ok {
		return ""
	}
	return str(nested, valueKey)
}

func stringSlice(value interface{}) []string {
	raw, ok := value.([]interface{})
	if !ok {
		return nil
	}
	result := make([]string, 0, len(raw))
	for _, item := range raw {
		if text, ok := item.(string); ok {
			result = append(result, text)
		}
	}
	return result
}
