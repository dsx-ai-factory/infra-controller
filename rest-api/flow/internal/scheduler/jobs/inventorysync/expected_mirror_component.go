// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package inventorysync

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strconv"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"github.com/uptrace/bun"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/common/utils"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/nicoapi"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
)

// Well-known label keys cloud REST stuffs onto an expected component's
// Metadata when calling Core. Mirrored here so this package doesn't import the
// cloud REST DB-model crate. Keep in sync with rest-api/db/pkg/db/model/common.go
// (ExpectedComponentLabel* constants).
//
// firmware_version is intentionally absent: that column on Flow's component
// table is owned by the runtime component-inventory sync, which reads what the
// BMC is actually running. Mirroring an "expected" version here would clobber
// the runtime value every cycle.
const (
	labelComponentManufacturer = "manufacturer"
	labelComponentModel        = "model"
	labelComponentSlotID       = "slot_id"
	labelComponentTrayIdx      = "tray_idx"
	labelComponentHostID       = "host_id"
	expectedDescriptionKey     = "expected_description"
	unknownPositionValue       = -1
)

// expectedComponentSpec is the normalised view of one Core expected_* row.
// Each Core type (ExpectedMachine / ExpectedSwitch / ExpectedPowerShelf) is
// flattened into this shape so mirrorExpectedComponents is single-typed.
//
// BMC credentials (bmc_username / bmc_password on the Core side) are
// intentionally omitted: those are factory-default creds whose live value is
// kept in Vault after site-explorer's password rotation. Copying the stale
// pre-rotation value into Flow's bmc table would just give a misleading
// fallback and spread secret material across one more store.
type expectedComponentSpec struct {
	Type           string
	Manufacturer   string
	SerialNumber   string
	Model          string
	Name           string
	Description    string
	SlotID         int
	TrayIndex      int
	HostID         int
	RackExternalID string
	BMC            expectedBMCSpec
	// preserveFields names mirror-managed integer columns whose source Core
	// label was malformed (non-integer string). The mirror keeps Flow's
	// existing value for these columns on UPDATE. INSERT writes the negative
	// unknown-position sentinel because there is no existing value to preserve.
	// populateLabelsIntoSpec logs the malformation either way so operators see
	// the Core data bug.
	preserveFields map[string]bool
}

func (s *expectedComponentSpec) markPreserve(field string) {
	if s.preserveFields == nil {
		s.preserveFields = make(map[string]bool)
	}
	s.preserveFields[field] = true
}

type expectedBMCSpec struct {
	MACAddress string
	IPAddress  string
}

// fieldChange captures one before/after value pair for change-logging. The
// strings are pre-formatted so the log site doesn't have to switch on type.
type fieldChange struct {
	field string
	old   string
	new   string
}

// machineDetailToSpec maps a Core ExpectedMachineDetail to the normalised
// component spec. ChassisSerialNumber is the natural identity field; the
// label-carried Manufacturer / Model / FirmwareVersion / SlotID / TrayIdx /
// HostID are the per-row metadata cloud REST writes via
// expectedComponentLabelsInput.ToProto().
func machineDetailToSpec(d nicoapi.ExpectedMachineDetail) expectedComponentSpec {
	s := expectedComponentSpec{
		Type:           devicetypes.ComponentTypeToString(devicetypes.ComponentTypeCompute),
		SerialNumber:   d.ChassisSerialNumber,
		Name:           d.Name,
		Description:    d.Description,
		RackExternalID: d.RackID,
		BMC: expectedBMCSpec{
			MACAddress: d.BMCMACAddress,
			IPAddress:  d.BMCIPAddress,
		},
	}
	populateLabelsIntoSpec(&s, d.Labels)
	return s
}

func switchDetailToSpec(d nicoapi.ExpectedSwitchDetail) expectedComponentSpec {
	s := expectedComponentSpec{
		Type:           devicetypes.ComponentTypeToString(devicetypes.ComponentTypeNVSwitch),
		SerialNumber:   d.SwitchSerialNumber,
		Name:           d.Name,
		Description:    d.Description,
		RackExternalID: d.RackID,
		BMC: expectedBMCSpec{
			MACAddress: d.BMCMACAddress,
			IPAddress:  d.BMCIPAddress,
		},
	}
	populateLabelsIntoSpec(&s, d.Labels)
	return s
}

func powerShelfDetailToSpec(d nicoapi.ExpectedPowerShelfDetail) expectedComponentSpec {
	s := expectedComponentSpec{
		Type:           devicetypes.ComponentTypeToString(devicetypes.ComponentTypePowerShelf),
		SerialNumber:   d.ShelfSerialNumber,
		Name:           d.Name,
		Description:    d.Description,
		RackExternalID: d.RackID,
		BMC: expectedBMCSpec{
			MACAddress: d.BMCMACAddress,
			IPAddress:  d.BMCIPAddress,
		},
	}
	populateLabelsIntoSpec(&s, d.Labels)
	return s
}

// populateLabelsIntoSpec fills in the label-derived fields on spec. Each int
// label parsed by parseLabelInt that turns out to be invalid is logged
// and marked in spec.preserveFields so the mirror's update path will keep
// Flow's existing value for that column instead of overwriting it with the
// unknown-position sentinel. spec.Type must already be set so the warn
// carries the component type for log filtering.
func populateLabelsIntoSpec(s *expectedComponentSpec, labels map[string]string) {
	s.Manufacturer = labels[labelComponentManufacturer]
	s.Model = labels[labelComponentModel]

	for _, lbl := range []struct {
		labelKey  string
		fieldName string
		assign    func(int)
	}{
		{labelComponentSlotID, "slot_id", func(v int) { s.SlotID = v }},
		{labelComponentTrayIdx, "tray_index", func(v int) { s.TrayIndex = v }},
		{labelComponentHostID, "host_id", func(v int) { s.HostID = v }},
	} {
		raw := labels[lbl.labelKey]
		v, ok := parseLabelInt(raw)
		lbl.assign(v)
		if ok {
			continue
		}
		s.markPreserve(lbl.fieldName)
		log.Warn().
			Str("type", s.Type).
			Str("serial", s.SerialNumber).
			Str("label", lbl.labelKey).
			Str("raw", raw).
			Msg("Expected-inventory mirror: Core label is not a non-negative integer; preserving Flow's existing value on update (insert path uses unknown position)")
	}
}

// parseLabelInt distinguishes an omitted or empty Core label (the authoritative
// unknown-position sentinel, ok=true) from a malformed or negative non-empty
// label (unknown-position sentinel, ok=false). A literal "0" remains valid.
// The caller preserves Flow's existing value on UPDATE only for invalid labels;
// an omitted or empty label authoritatively clears a prior position.
func parseLabelInt(raw string) (int, bool) {
	if raw == "" {
		return unknownPositionValue, true
	}
	n, err := strconv.Atoi(raw)
	if err != nil || n < 0 {
		return unknownPositionValue, false
	}
	return n, true
}

// pullExpectedMachines / Switches / PowerShelves apply the same single guard
// as pullExpectedRacks: an RPC error returns rpcOK=false so the caller leaves
// Flow untouched. A successful but empty result is authoritative and the
// caller soft-deletes every Flow row of that type (Core saying "none" is a
// real state, not a blip).

func pullExpectedMachines(ctx context.Context, c nicoapi.Client) (rows []nicoapi.ExpectedMachineDetail, rpcOK bool) {
	rows, err := c.GetAllExpectedMachineDetails(ctx)
	if err != nil {
		log.Error().Err(err).Msg("Expected-inventory mirror: pulling expected machines from Core failed; skipping machine mirror this cycle")
		return nil, false
	}
	if len(rows) == 0 {
		log.Warn().Msg("Expected-inventory mirror: Core returned zero expected machines; mirror will soft-delete all Flow compute components this cycle")
	}
	return rows, true
}

func pullExpectedSwitches(ctx context.Context, c nicoapi.Client) (rows []nicoapi.ExpectedSwitchDetail, rpcOK bool) {
	rows, err := c.GetAllExpectedSwitchDetails(ctx)
	if err != nil {
		log.Error().Err(err).Msg("Expected-inventory mirror: pulling expected switches from Core failed; skipping switch mirror this cycle")
		return nil, false
	}
	if len(rows) == 0 {
		log.Warn().Msg("Expected-inventory mirror: Core returned zero expected switches; mirror will soft-delete all Flow NVSwitch components this cycle")
	}
	return rows, true
}

func pullExpectedPowerShelves(ctx context.Context, c nicoapi.Client) (rows []nicoapi.ExpectedPowerShelfDetail, rpcOK bool) {
	rows, err := c.GetAllExpectedPowerShelfDetails(ctx)
	if err != nil {
		log.Error().Err(err).Msg("Expected-inventory mirror: pulling expected power shelves from Core failed; skipping power-shelf mirror this cycle")
		return nil, false
	}
	if len(rows) == 0 {
		log.Warn().Msg("Expected-inventory mirror: Core returned zero expected power shelves; mirror will soft-delete all Flow power-shelf components this cycle")
	}
	return rows, true
}

// mirrorExpectedComponents reconciles Flow's component table for a single
// component type against the supplied normalised specs. A component is
// identified by its host BMC's MAC address, which bmc.mac_address makes unique
// across the table; (manufacturer, serial_number) is a fallback for rows no MAC
// can reach and is otherwise descriptive metadata. Resurrect behaviour is
// symmetrical to the rack mirror so transient Core absence doesn't cause UUID
// churn.
//
// rackIDByExtID resolves a Core rack_id string (e.g. "a12") to the Flow rack
// UUID. A spec whose RackExternalID can't be resolved is mirrored with a NULL
// rack_id (the documented "ingested but not yet assigned to a rack" state) so
// the component isn't lost while the rack association heals on a later cycle.
//
// componentType is the model.Component.Type value the caller is mirroring
// ("Compute" / "NVSwitch" / "PowerShelf"); it gates the per-type DB load and
// the delete scope so machines and switches never interfere with each other.
//
// The caller only invokes this after a successful Core RPC, so an empty specs
// slice is authoritative: it means Core genuinely has no components of this
// type and every live Flow row of the type is soft-deleted. (Transient Core
// unavailability must surface as an RPC error, which short-circuits before
// this function is reached.)
//
// All writes for one type's reconciliation land in a single transaction.
func mirrorExpectedComponents(
	ctx context.Context,
	pool *cdb.Session,
	componentType string,
	specs []expectedComponentSpec,
	rackIDByExtID map[string]uuid.UUID,
) mirrorResult {
	result := mirrorResult{resource: componentType, pulled: len(specs)}

	existing, err := getAllComponentsByTypeIncludingDeleted(ctx, pool.DB, componentType)
	if err != nil {
		log.Error().Err(err).Str("type", componentType).Msg("Expected-inventory mirror: loading Flow components failed; skipping component mirror this cycle")
		return result
	}
	flowNaturalKeyOwners, err := getComponentNaturalKeyOwnersIncludingDeleted(ctx, pool.DB)
	if err != nil {
		log.Error().Err(err).Str("type", componentType).Msg("Expected-inventory mirror: loading Flow component natural-key owners failed; skipping component mirror this cycle")
		return result
	}

	flowByHostMAC := make(map[string]*model.Component, len(existing))
	flowByNaturalKey := make(map[string]*model.Component, len(existing))
	for i := range existing {
		c := &existing[i]
		for _, mac := range hostBMCMACs(c) {
			flowByHostMAC[mac] = c
		}
		if key := naturalKeyOrEmpty(c.Manufacturer, c.SerialNumber); key != "" {
			flowByNaturalKey[key] = c
		}
	}

	// Expected inventory supplies only the Host BMC here; associated DPU BMCs
	// are reconciled from actual Core inventory by reconcileDpuBMCs.
	type componentMirrorInsert struct {
		component                    model.Component
		hostBMC                      model.BMC
		releaseConflictingNaturalKey bool
	}
	type componentMirrorUpdate struct {
		component                    model.Component
		hostBMCOps                   bmcOps
		releaseConflictingNaturalKey bool
	}
	type componentMirrorPlan struct {
		toInsert []componentMirrorInsert
		toUpdate []componentMirrorUpdate
		toDelete []model.Component
	}
	var p componentMirrorPlan

	// seenMACs / seenNaturalKeys: every host BMC MAC and every complete
	// (manufacturer, serial) pair Core is still reporting this cycle, recorded
	// BEFORE any validity / dedup skip so a partially-populated Core row reads
	// as a blip rather than an absence and can't drive a soft-delete.
	// plannedMACs / plannedNaturalKeys: values already queued this cycle, so
	// two Core specs can't collide on bmc's primary key or on
	// component_manufacturer_serial_idx.
	seenMACs := make(map[string]struct{}, len(specs))
	seenNaturalKeys := make(map[string]struct{}, len(specs))
	plannedMACs := make(map[string]struct{}, len(specs))
	plannedNaturalKeys := make(map[string]struct{}, len(specs))

	for _, s := range specs {
		mac := utils.NormalizeMAC(s.BMC.MACAddress)
		if mac != "" {
			seenMACs[mac] = struct{}{}
		}
		naturalKey := naturalKeyOrEmpty(s.Manufacturer, s.SerialNumber)
		if naturalKey != "" {
			seenNaturalKeys[naturalKey] = struct{}{}
		}

		if !specValid(s) {
			log.Warn().
				Str("type", componentType).
				Str("serial", s.SerialNumber).
				Str("manufacturer", s.Manufacturer).
				Msg("Expected-inventory mirror: skipping Core expected component with no BMC MAC address; Flow has no identity to mirror it under")
			result.skippedNoIDOrKey++
			continue
		}

		// One MAC on two Core specs is a Core-side fault: bmc.mac_address is
		// that table's primary key, so the second spec has nowhere to land.
		if _, planned := plannedMACs[mac]; planned {
			log.Warn().
				Str("type", componentType).
				Str("serial", s.SerialNumber).
				Str("bmc_mac", s.BMC.MACAddress).
				Msg("Expected-inventory mirror: Core reported this BMC MAC address on more than one expected component; skipping the later occurrence")
			continue
		}
		plannedMACs[mac] = struct{}{}

		// Two components can't both store the same pair —
		// component_manufacturer_serial_idx would abort the type's
		// transaction. Drop the labels off the loser rather than the
		// component: the MAC is its identity and the labels are metadata.
		if naturalKey != "" {
			if _, planned := plannedNaturalKeys[naturalKey]; planned {
				log.Warn().
					Str("type", componentType).
					Str("manufacturer", s.Manufacturer).
					Str("serial", s.SerialNumber).
					Str("bmc_mac", s.BMC.MACAddress).
					Msg("Expected-inventory mirror: Core reported this manufacturer and serial number on more than one expected component; mirroring the later one without them")
				s.Manufacturer = ""
				s.SerialNumber = ""
				naturalKey = ""
			} else {
				plannedNaturalKeys[naturalKey] = struct{}{}
			}
		}

		rackID, ok := resolveRackID(s, rackIDByExtID)
		if !ok {
			// Core references a rack Flow doesn't currently know about
			// (rack mirror dropped it this cycle, or Core/Flow have a
			// one-cycle skew). Per the mirror contract Core is the source
			// of truth and the component is still expected; soft-deleting
			// it would lose its UUID. component.rack_id is nullable and
			// has no FK, so writing uuid.Nil (NULL) is the documented
			// "ingested but not yet assigned to a rack" state and lets
			// the rack association heal on a subsequent cycle.
			log.Warn().
				Str("type", componentType).
				Str("serial", s.SerialNumber).
				Str("rack_external_id", s.RackExternalID).
				Msg("Expected-inventory mirror: Core's rack_id is not in Flow's rack table; mirroring component with NULL rack_id (rack association will heal next cycle once the rack reappears)")
			rackID = uuid.Nil
		}

		desired := componentFromSpec(s, rackID)

		// Match on the host BMC MAC first. The natural key is a fallback for
		// rows the MAC can't reach: those the AddComponent gRPC created with
		// no BMC at all, and those whose BMC board was swapped so Core now
		// reports a MAC Flow has never seen. Either way the match adopts the
		// existing UUID and planBMCReconciliation repoints the BMC row.
		cur := flowByHostMAC[mac]
		if cur == nil && naturalKey != "" {
			cur = flowByNaturalKey[naturalKey]
		}

		if cur != nil {
			candidate := *cur
			needUpdate := false
			if candidate.DeletedAt != nil {
				candidate.DeletedAt = nil
				needUpdate = true
				result.resurrected++
				log.Info().
					Str("type", componentType).
					Str("serial", candidate.SerialNumber).
					Str("component_id", candidate.ID.String()).
					Msg("Expected-inventory mirror: resurrecting soft-deleted component")
			}

			diffs := diffComponentFields(&candidate, &desired, s)
			if len(diffs) > 0 {
				applyComponentChanges(&candidate, &desired, s)
				needUpdate = true
				logComponentChanges(componentType, candidate.ID, candidate.SerialNumber, diffs)
			}

			bmcOps := planBMCReconciliation(&candidate, s.BMC)
			if needUpdate || bmcOps.insert != nil || bmcOps.update != nil || len(bmcOps.deletes) > 0 {
				p.toUpdate = append(p.toUpdate, componentMirrorUpdate{
					component:                    candidate,
					hostBMCOps:                   bmcOps,
					releaseConflictingNaturalKey: componentNaturalKeyOwnedByOther(flowNaturalKeyOwners, &candidate),
				})
			}
			continue
		}

		p.toInsert = append(p.toInsert, componentMirrorInsert{
			component: desired,
			hostBMC: model.BMC{
				MacAddress: s.BMC.MACAddress,
				Type:       devicetypes.BMCTypeToString(devicetypes.BMCTypeHost),
				IPAddress:  optionalString(s.BMC.IPAddress),
			},
			releaseConflictingNaturalKey: componentNaturalKeyOwnedByOther(flowNaturalKeyOwners, &desired),
		})
		log.Info().
			Str("type", componentType).
			Str("serial", desired.SerialNumber).
			Str("manufacturer", desired.Manufacturer).
			Msg("Expected-inventory mirror: inserting new component from Core")
	}

	for i := range existing {
		c := &existing[i]
		if c.DeletedAt != nil {
			continue
		}
		macs := hostBMCMACs(c)
		key := naturalKeyOrEmpty(c.Manufacturer, c.SerialNumber)
		if len(macs) == 0 && key == "" {
			// With the expected mirror enabled, a successful Core response is the
			// authoritative snapshot for this component type. This row has no host
			// BMC or complete fallback identity with which to join that snapshot;
			// keeping it live would leave stale inventory visible to list/count and
			// actual-drift paths. Remove it with the other absent expected rows.
			p.toDelete = append(p.toDelete, *c)
			continue
		}
		if stillReportedByCore(macs, key, seenMACs, seenNaturalKeys) {
			continue
		}
		p.toDelete = append(p.toDelete, *c)
		log.Info().
			Str("type", componentType).
			Str("serial", c.SerialNumber).
			Str("component_id", c.ID.String()).
			Msg("Expected-inventory mirror: soft-deleting component absent from Core")
	}

	if len(p.toInsert) == 0 && len(p.toUpdate) == 0 && len(p.toDelete) == 0 {
		return result
	}

	now := time.Now()
	softDeleted := 0
	if err := pool.RunInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		for i := range p.toInsert {
			entry := &p.toInsert[i]
			if entry.releaseConflictingNaturalKey {
				err := releaseComponentNaturalKey(ctx, tx, &entry.component, now)
				if err != nil {
					return err
				}
			}
			_, err := tx.NewInsert().Model(&entry.component).Exec(ctx)
			if err != nil {
				return fmt.Errorf("insert component %q: %w", entry.component.SerialNumber, err)
			}
			entry.hostBMC.ComponentID = entry.component.ID
			proceed, err := evictHostBMCOrphanForInsert(ctx, tx, entry.hostBMC.MacAddress, entry.component.ID)
			if err != nil {
				return err
			}
			if proceed {
				_, err := tx.NewInsert().Model(&entry.hostBMC).Exec(ctx)
				if err != nil {
					return fmt.Errorf("insert BMC for component %q: %w", entry.component.SerialNumber, err)
				}
			}
		}
		for i := range p.toUpdate {
			entry := &p.toUpdate[i]
			if entry.releaseConflictingNaturalKey {
				err := releaseComponentNaturalKey(ctx, tx, &entry.component, now)
				if err != nil {
					return err
				}
			}
			// Mirror-managed columns only. external_id / power_state /
			// firmware_version / status / health are owned by the actual-sync loop
			// and leak_status by the leak-detection loop; a full-model
			// UPDATE would clobber them with the snapshot read
			// at the top of this pass. WhereAllWithDeleted is required so a
			// resurrection (deleted_at cleared in Go) actually matches the
			// tombstone row — bun otherwise appends "deleted_at IS NULL" to
			// the UPDATE and the resurrect would silently match zero rows.
			entry.component.UpdatedAt = now
			expectedDescription, _ := entry.component.Description[expectedDescriptionKey].(string)
			err := updateMirroredComponent(ctx, tx, &entry.component, expectedDescription)
			if err != nil {
				return fmt.Errorf("update component %q: %w", entry.component.SerialNumber, err)
			}
			ops := entry.hostBMCOps
			for j := range ops.deletes {
				if _, err := tx.NewDelete().Model(&ops.deletes[j]).Where("mac_address = ?", ops.deletes[j].MacAddress).ForceDelete().Exec(ctx); err != nil {
					return fmt.Errorf("delete BMC %q: %w", ops.deletes[j].MacAddress, err)
				}
			}
			if ops.insert != nil {
				ops.insert.ComponentID = entry.component.ID
				proceed, err := evictHostBMCOrphanForInsert(ctx, tx, ops.insert.MacAddress, entry.component.ID)
				if err != nil {
					return err
				}
				if proceed {
					if _, err := tx.NewInsert().Model(ops.insert).Exec(ctx); err != nil {
						return fmt.Errorf("insert BMC for component %q: %w", entry.component.SerialNumber, err)
					}
				}
			}
			if ops.update != nil {
				if _, err := tx.NewUpdate().Model(ops.update).Column("ip_address").Where("mac_address = ?", ops.update.MacAddress).Exec(ctx); err != nil {
					return fmt.Errorf("update BMC %q: %w", ops.update.MacAddress, err)
				}
			}
		}
		for i := range p.toDelete {
			deleteResult, err := tx.NewDelete().Model(&p.toDelete[i]).Where("id = ?", p.toDelete[i].ID).Exec(ctx)
			if err != nil {
				return fmt.Errorf("soft-delete component %q: %w", p.toDelete[i].SerialNumber, err)
			}
			rowsAffected, err := deleteResult.RowsAffected()
			if err != nil {
				return fmt.Errorf("count soft-deleted component %q: %w", p.toDelete[i].SerialNumber, err)
			}
			if rowsAffected != 1 {
				return fmt.Errorf("soft-delete component %q affected %d rows, expected 1", p.toDelete[i].SerialNumber, rowsAffected)
			}
			softDeleted += int(rowsAffected)
		}
		return nil
	}); err != nil {
		log.Error().Err(err).Str("type", componentType).Msg("Expected-inventory mirror: component reconciliation transaction failed; mirror is no-op this cycle")
		// Tx rolled back: every per-spec decision logged above represents
		// intent, not committed state. Strip success-side counters so the
		// summary log line reflects what actually landed. pulled and
		// skippedNoIDOrKey survive: pulled is input size; skippedNoIDOrKey
		// is decided before we ever opened the tx, so neither is
		// invalidated by the rollback.
		result.resurrected = 0
		return result
	}

	result.inserted = len(p.toInsert)
	result.updated = len(p.toUpdate)
	result.softDeleted = softDeleted
	return result
}

// updateMirroredComponent persists mirror-owned scalar fields and changes only
// Core's reserved description key against the current database value. Keeping
// the JSONB mutation in SQL prevents a stale reconciliation snapshot from
// replacing runtime or operator entries written after the snapshot was read.
func updateMirroredComponent(ctx context.Context, idb bun.IDB, component *model.Component, expectedDescription string) error {
	var rackID any
	if component.RackID != uuid.Nil {
		rackID = component.RackID
	}
	query := idb.NewUpdate().
		Model((*model.Component)(nil)).
		// A resurrected row may not keep its old machine link: a live row can
		// own that ID now. Actual sync relinks it by BMC MAC.
		Set("external_id = CASE WHEN deleted_at IS NOT NULL THEN NULL ELSE external_id END").
		Set("name = ?", component.Name).
		Set("model = ?", component.Model).
		Set("manufacturer = NULLIF(?::text, '')", component.Manufacturer).
		Set("serial_number = NULLIF(?::text, '')", component.SerialNumber).
		Set("slot_id = ?", component.SlotID).
		Set("tray_index = ?", component.TrayIndex).
		Set("host_id = ?", component.HostID).
		Set("rack_id = ?", rackID).
		Set("deleted_at = ?", component.DeletedAt).
		Set("updated_at = ?", component.UpdatedAt).
		WhereAllWithDeleted().
		Where("id = ?", component.ID)
	if expectedDescription == "" {
		query.Set("description = NULLIF((CASE WHEN jsonb_typeof(description) = 'object' THEN description ELSE '{}'::jsonb END) - ?::text, '{}'::jsonb)", expectedDescriptionKey)
	} else {
		query.Set(
			"description = jsonb_set(CASE WHEN jsonb_typeof(description) = 'object' THEN description ELSE '{}'::jsonb END, ARRAY[?::text], to_jsonb(?::text), true)",
			expectedDescriptionKey,
			expectedDescription,
		)
	}
	_, err := query.Exec(ctx)
	return err
}

// specValid rejects a Core row carrying no BMC MAC address. The MAC is the
// mirrored component's identity, so without one the row could not be matched
// again on any later cycle. Manufacturer and serial number are descriptive
// metadata and may be absent.
func specValid(s expectedComponentSpec) bool {
	return s.BMC.MACAddress != ""
}

// hostBMCMACs returns the normalised MAC of every type='Host' BMC on the
// component. bmc.mac_address is that table's primary key, so a MAC belongs to
// exactly one component and each of these identifies this row uniquely. A
// component carrying several host BMCs is an ingestion fault that
// planBMCReconciliation reduces to one; until it does, accepting any of them
// keeps the component reachable.
func hostBMCMACs(c *model.Component) []string {
	hostType := devicetypes.BMCTypeToString(devicetypes.BMCTypeHost)
	var macs []string
	for i := range c.BMCs {
		if c.BMCs[i].Type != hostType || c.BMCs[i].MacAddress == "" {
			continue
		}
		macs = append(macs, utils.NormalizeMAC(c.BMCs[i].MacAddress))
	}
	return macs
}

// stillReportedByCore reports whether what Core sent this cycle covers the
// component, by any of its host BMC MACs or by its complete chassis pair.
// Either alone is enough: a BMC board swap changes the MAC while the pair
// holds, and a relabelled chassis changes the pair while the MAC holds.
func stillReportedByCore(macs []string, naturalKey string, seenMACs, seenNaturalKeys map[string]struct{}) bool {
	for _, mac := range macs {
		if _, ok := seenMACs[mac]; ok {
			return true
		}
	}
	if naturalKey == "" {
		return false
	}
	_, ok := seenNaturalKeys[naturalKey]
	return ok
}

// componentNaturalKeyOwnedByOther reports whether the initial Flow snapshot
// contains another row holding the desired (manufacturer, serial_number) pair. The transaction must
// release that row before applying Core's authoritative labels. Using the
// initial snapshot keeps this true for both sides of a swap regardless of spec
// order.
func componentNaturalKeyOwnedByOther(
	flowByNaturalKey map[string]*model.Component,
	desired *model.Component,
) bool {
	key := naturalKeyOrEmpty(desired.Manufacturer, desired.SerialNumber)
	if key == "" {
		return false
	}
	owner := flowByNaturalKey[key]
	return owner != nil && owner.ID != desired.ID
}

// releaseComponentNaturalKey clears a desired (manufacturer, serial_number)
// pair from any other
// Flow component before an INSERT or UPDATE claims it. Host BMC MAC is the
// authoritative component identity, so a stale natural-key holder must not
// prevent a label correction. Clearing first also permits transfers and swaps
// to converge within one transaction. The unique index guarantees that at
// most one other row can be changed.
func releaseComponentNaturalKey(
	ctx context.Context,
	tx bun.Tx,
	desired *model.Component,
	now time.Time,
) error {
	if naturalKeyOrEmpty(desired.Manufacturer, desired.SerialNumber) == "" {
		return nil
	}

	query := tx.NewUpdate().
		Model(&model.Component{}).
		Set("manufacturer = NULL").
		Set("serial_number = NULL").
		Set("updated_at = ?", now).
		Where("manufacturer = ?", desired.Manufacturer).
		Where("serial_number = ?", desired.SerialNumber).
		WhereAllWithDeleted()
	if desired.ID != uuid.Nil {
		query = query.Where("id <> ?", desired.ID)
	}

	updateResult, err := query.Exec(ctx)
	if err != nil {
		return fmt.Errorf("release natural key for component %q: %w", desired.Name, err)
	}
	rowsAffected, err := updateResult.RowsAffected()
	if err != nil {
		return fmt.Errorf("count released natural keys for component %q: %w", desired.Name, err)
	}
	if rowsAffected > 1 {
		return fmt.Errorf("release natural key for component %q affected %d rows, expected at most 1", desired.Name, rowsAffected)
	}
	if rowsAffected == 1 {
		log.Info().
			Str("component_id", desired.ID.String()).
			Str("manufacturer", desired.Manufacturer).
			Str("serial", desired.SerialNumber).
			Msg("Expected-inventory mirror: released occupied natural key for authoritative component update")
	}
	return nil
}

// resolveRackID translates Core's rack_id string into the Flow Rack.ID
// resolved by the rack mirror earlier in the same cycle. An empty
// RackExternalID is allowed and resolves to uuid.Nil — the Component model
// already documents that "uuid.Nil when the component has been ingested but
// is not yet assigned to a rack". A non-empty value that doesn't resolve is
// rejected; risking a foreign-key violation (or worse, silently mis-routing
// a component into the wrong rack) is worse than skipping the row.
func resolveRackID(s expectedComponentSpec, rackIDByExtID map[string]uuid.UUID) (uuid.UUID, bool) {
	if s.RackExternalID == "" {
		return uuid.Nil, true
	}
	id, ok := rackIDByExtID[s.RackExternalID]
	return id, ok
}

// componentFromSpec builds the model.Component the mirror would insert for
// this spec. Mirror-managed fields only — ComponentID/external_id (runtime
// sync), PowerState (runtime), Status (lifecycle), LeakStatus (leak-detection
// loop), IngestedAt are all left at their zero values so they don't clobber
// state owned by other code paths when this struct is used as the "desired"
// side of an UPDATE.
func componentFromSpec(s expectedComponentSpec, rackID uuid.UUID) model.Component {
	name := s.Name
	if name == "" {
		// Component.Name is part of the user-visible identity but the table
		// doesn't enforce non-empty; matching Flow's lenient default keeps
		// inserts safe when Core omits the name.
		name = s.SerialNumber
	}
	return model.Component{
		Name:         name,
		Type:         s.Type,
		Manufacturer: s.Manufacturer,
		SerialNumber: s.SerialNumber,
		Model:        s.Model,
		Description:  componentDescriptionWithExpected(nil, s.Description),
		SlotID:       s.SlotID,
		TrayIndex:    s.TrayIndex,
		HostID:       s.HostID,
		RackID:       rackID,
	}
}

// componentDescriptionWithExpected returns a copy with only Core's reserved
// description key changed. An empty expected description removes that key,
// while values owned by runtime sync or operators remain untouched.
func componentDescriptionWithExpected(existing map[string]any, expected string) map[string]any {
	description := make(map[string]any, len(existing)+1)
	for key, value := range existing {
		description[key] = value
	}
	if expected == "" {
		delete(description, expectedDescriptionKey)
	} else {
		description[expectedDescriptionKey] = expected
	}
	if len(description) == 0 {
		return nil
	}
	return description
}

// applyComponentChanges copies mirror-managed fields from desired into
// existing. Type, runtime (ComponentID, PowerState, FirmwareVersion), lifecycle
// (Status, IngestedAt) and audit (CreatedAt, UpdatedAt) are intentionally not
// touched. Fields named in spec.preserveFields are also skipped — those are the
// columns whose Core labels were malformed and so should keep Flow's existing
// value rather than be overwritten with the unknown-position sentinel.
//
// Manufacturer and serial number are descriptive metadata owned by Core. The
// host BMC MAC identifies the mirrored component, so corrected or cleared
// chassis labels overwrite Flow's current values without changing its UUID.
func applyComponentChanges(existing, desired *model.Component, spec expectedComponentSpec) {
	existing.Name = desired.Name
	existing.Model = desired.Model
	existing.Description = componentDescriptionWithExpected(existing.Description, spec.Description)
	existing.RackID = desired.RackID
	existing.Manufacturer = desired.Manufacturer
	existing.SerialNumber = desired.SerialNumber
	if !spec.preserveFields["slot_id"] {
		existing.SlotID = desired.SlotID
	}
	if !spec.preserveFields["tray_index"] {
		existing.TrayIndex = desired.TrayIndex
	}
	if !spec.preserveFields["host_id"] {
		existing.HostID = desired.HostID
	}
}

// diffComponentFields returns the per-field deltas the mirror would apply.
// Used both to decide whether an UPDATE is needed and to log what changed.
// Fields the mirror doesn't manage (external_id / status / power_state /
// firmware_version / health / timestamps) are deliberately omitted; comparing them
// would queue UPDATE rows for state owned by other loops. Fields named in
// spec.preserveFields are also skipped so a malformed Core label can't
// drive a spurious UPDATE that would clobber Flow's value with the
// unknown-position sentinel.
func diffComponentFields(existing, desired *model.Component, spec expectedComponentSpec) []fieldChange {
	var diffs []fieldChange
	if existing.Name != desired.Name {
		diffs = append(diffs, fieldChange{"name", existing.Name, desired.Name})
	}
	if existing.Model != desired.Model {
		diffs = append(diffs, fieldChange{"model", existing.Model, desired.Model})
	}
	if existing.Manufacturer != desired.Manufacturer {
		diffs = append(diffs, fieldChange{"manufacturer", existing.Manufacturer, desired.Manufacturer})
	}
	if existing.SerialNumber != desired.SerialNumber {
		diffs = append(diffs, fieldChange{"serial_number", existing.SerialNumber, desired.SerialNumber})
	}
	existingDescription, hasExpectedDescription := existing.Description[expectedDescriptionKey]
	if spec.Description == "" {
		if hasExpectedDescription {
			diffs = append(diffs, fieldChange{expectedDescriptionKey, fmt.Sprint(existingDescription), ""})
		}
	} else if current, ok := existingDescription.(string); !ok || current != spec.Description {
		diffs = append(diffs, fieldChange{expectedDescriptionKey, fmt.Sprint(existingDescription), spec.Description})
	}
	if !spec.preserveFields["slot_id"] && existing.SlotID != desired.SlotID {
		diffs = append(diffs, fieldChange{"slot_id", strconv.Itoa(existing.SlotID), strconv.Itoa(desired.SlotID)})
	}
	if !spec.preserveFields["tray_index"] && existing.TrayIndex != desired.TrayIndex {
		diffs = append(diffs, fieldChange{"tray_index", strconv.Itoa(existing.TrayIndex), strconv.Itoa(desired.TrayIndex)})
	}
	if !spec.preserveFields["host_id"] && existing.HostID != desired.HostID {
		diffs = append(diffs, fieldChange{"host_id", strconv.Itoa(existing.HostID), strconv.Itoa(desired.HostID)})
	}
	if existing.RackID != desired.RackID {
		diffs = append(diffs, fieldChange{"rack_id", existing.RackID.String(), desired.RackID.String()})
	}
	return diffs
}

// logComponentChanges emits one INFO line per mirror cycle per component that
// actually changed, listing the fields the mirror is about to write. Done
// before the transaction so the line is preserved even if the tx rolls back
// (caller surfaces the rollback at ERROR separately).
func logComponentChanges(componentType string, id uuid.UUID, serial string, diffs []fieldChange) {
	evt := log.Info().
		Str("type", componentType).
		Str("component_id", id.String()).
		Str("serial", serial)
	for _, d := range diffs {
		evt = evt.Str("change."+d.field+".old", d.old).Str("change."+d.field+".new", d.new)
	}
	evt.Msg("Expected-inventory mirror: updating component from Core")
}

// bmcOps captures the set of writes the mirror plans against the BMC table
// for one component. The deletes slice can be longer than one entry: a
// well-formed component carries exactly one type='Host' BMC, but ingestion
// bugs and data drift can leave several, and the mirror hard-deletes the
// stale ones so Core's "exactly one host BMC" view is enforced.
type bmcOps struct {
	insert  *model.BMC
	update  *model.BMC
	deletes []model.BMC
}

// planBMCReconciliation works out the BMC writes needed to make this
// component's host-BMC row match the spec. Only type='Host' BMCs are
// considered: Core's ExpectedMachine describes the host BMC only, the DPU
// BMC's MAC/IP isn't a field there. Non-host rows are left strictly alone;
// they're owned by the ingestion path or runtime discovery.
//
// Cases:
//   - No existing host BMC: insert the spec'd one.
//   - Exactly one existing host BMC matching the spec MAC: update its IP if
//     it drifted.
//   - One or more existing host BMCs and at most one matches the spec MAC:
//     keep the matching one (IP-drift update if needed); hard-delete every
//     non-matching host BMC. Multiple host BMCs is an ingestion bug; the
//     mirror cleans it up since Core's authoritative view is one.
//   - One or more existing host BMCs and none match the spec MAC: hard-delete
//     all of them and insert the spec'd one. This is the MAC-change path
//     (chassis got a new BMC board) generalised over an existing dirty state.
func planBMCReconciliation(component *model.Component, spec expectedBMCSpec) (ops bmcOps) {
	hostType := devicetypes.BMCTypeToString(devicetypes.BMCTypeHost)
	want := model.BMC{
		MacAddress:  spec.MACAddress,
		Type:        hostType,
		IPAddress:   optionalString(spec.IPAddress),
		ComponentID: component.ID,
	}

	var hosts []model.BMC
	for i := range component.BMCs {
		if component.BMCs[i].Type == hostType {
			hosts = append(hosts, component.BMCs[i])
		}
	}

	if len(hosts) > 1 {
		log.Warn().
			Str("component_id", component.ID.String()).
			Str("serial", component.SerialNumber).
			Int("host_bmc_count", len(hosts)).
			Msg("Expected-inventory mirror: component has multiple type='Host' BMC rows (Flow data should have at most one); extras will be hard-deleted to match Core")
	}

	// Pick the one matching the spec MAC; that's the keeper.
	var keeper *model.BMC
	for i := range hosts {
		if hosts[i].MacAddress == spec.MACAddress {
			keeper = &hosts[i]
			break
		}
	}

	if keeper != nil {
		for i := range hosts {
			if hosts[i].MacAddress == keeper.MacAddress {
				continue
			}
			ops.deletes = append(ops.deletes, hosts[i])
		}
		if !equalOptionalString(keeper.IPAddress, want.IPAddress) {
			updated := *keeper
			updated.IPAddress = want.IPAddress
			ops.update = &updated
		}
		return ops
	}

	// No host BMC matches the spec MAC. Insert the new one; hard-delete
	// any stale host rows. ComponentID stays the same so downstream FKs
	// keep resolving.
	ops.insert = &want
	ops.deletes = append(ops.deletes, hosts...)
	return ops
}

// evictHostBMCOrphanForInsert clears the way to INSERT a host BMC whose
// mac_address may already be taken. The bmc table's PK is the MAC alone, so a
// collision would fail the INSERT and roll back the whole component-mirror tx.
// It returns whether the caller should proceed with the INSERT:
//
//   - No existing row with that MAC: proceed (nothing in the way).
//   - Existing row is type='Host' on a different component: hard-delete it
//     (Core's claim wins; a host BMC card physically moved chassis) and
//     proceed. Logged loudly as a data-corruption signal.
//   - Existing row is type='Host' on the same component: don't re-insert
//     (it's already there); proceed=false.
//   - Existing row is NOT type='Host' (e.g. a DPU BMC): refuse. The mirror
//     never owns non-host BMCs, and the bmc table has no soft-delete, so
//     hard-deleting another component's DPU row would be unrecoverable data
//     loss. Skip this one host-BMC insert and log an error instead of
//     aborting the whole type's mirror.
func evictHostBMCOrphanForInsert(ctx context.Context, tx bun.Tx, mac string, newOwnerID uuid.UUID) (proceed bool, err error) {
	hostType := devicetypes.BMCTypeToString(devicetypes.BMCTypeHost)

	var orphan model.BMC
	err = tx.NewSelect().
		Model(&orphan).
		Where("mac_address = ?", mac).
		Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return true, nil
	}
	if err != nil {
		return false, fmt.Errorf("look up potential BMC orphan %q: %w", mac, err)
	}

	if orphan.Type != hostType {
		log.Error().
			Str("bmc_mac", mac).
			Str("existing_type", orphan.Type).
			Str("existing_owner_component_id", orphan.ComponentID.String()).
			Str("new_owner_component_id", newOwnerID.String()).
			Msg("Expected-inventory mirror: Core's host BMC MAC collides with an existing non-host BMC; refusing to evict it, skipping this host BMC insert (manual data cleanup required)")
		return false, nil
	}

	if orphan.ComponentID == newOwnerID {
		return false, nil
	}

	if _, err := tx.NewDelete().
		Model(&orphan).
		Where("mac_address = ?", mac).
		ForceDelete().
		Exec(ctx); err != nil {
		return false, fmt.Errorf("evict orphan host BMC %q from component %s: %w", mac, orphan.ComponentID, err)
	}
	log.Warn().
		Str("bmc_mac", mac).
		Str("orphan_owner_component_id", orphan.ComponentID.String()).
		Str("new_owner_component_id", newOwnerID.String()).
		Msg("Expected-inventory mirror: host BMC MAC already owned by a different component; evicted to honour Core's claim")
	return true, nil
}

func optionalString(s string) *string {
	if s == "" {
		return nil
	}
	out := s
	return &out
}

func equalOptionalString(a, b *string) bool {
	if a == nil && b == nil {
		return true
	}
	if a == nil || b == nil {
		return false
	}
	return *a == *b
}

// getAllComponentsByTypeIncludingDeleted loads every row of the given type,
// soft-deleted included, with BMCs preloaded so the per-component BMC
// reconciliation in mirrorExpectedComponents can read them without a second
// round-trip per row. The "including deleted" semantics matches the rack
// mirror's getAllRacksIncludingDeleted: it's how the resurrect path knows a
// row exists, and how the delete path avoids double-deleting.
func getAllComponentsByTypeIncludingDeleted(ctx context.Context, idb bun.IDB, componentType string) ([]model.Component, error) {
	var components []model.Component
	err := idb.NewSelect().
		Model(&components).
		Where("type = ?", componentType).
		WhereAllWithDeleted().
		Relation("BMCs").
		Scan(ctx)
	if err != nil {
		return nil, err
	}
	return components, nil
}

// getComponentNaturalKeyOwnersIncludingDeleted returns complete natural-key
// owners across every component type. The database uniqueness constraint is
// global, so a type-scoped reconciliation must release an owner of another
// type before claiming the pair.
func getComponentNaturalKeyOwnersIncludingDeleted(ctx context.Context, idb bun.IDB) (map[string]*model.Component, error) {
	var components []model.Component
	err := idb.NewSelect().
		Model(&components).
		Column("id", "manufacturer", "serial_number").
		Where("manufacturer IS NOT NULL").
		Where("serial_number IS NOT NULL").
		WhereAllWithDeleted().
		Scan(ctx)
	if err != nil {
		return nil, err
	}

	owners := make(map[string]*model.Component, len(components))
	for i := range components {
		owners[naturalKey(components[i].Manufacturer, components[i].SerialNumber)] = &components[i]
	}
	return owners, nil
}
