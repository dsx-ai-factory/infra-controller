// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package expectedmachine

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"go.temporal.io/sdk/testsuite"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/extra/bundebug"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	cwu "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// testTemporalSiteClientPool Building site client pool
func testTemporalSiteClientPool(t *testing.T) *sc.ClientPool {
	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)

	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)

	tSiteClientPool := sc.NewClientPool(tcfg)
	return tSiteClientPool
}

func testExpectedMachineInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))
	return dbSession
}

func testExpectedMachineSetupSchema(t *testing.T, dbSession *cdb.Session) {
	// create Infrastructure Provider table
	err := dbSession.DB.ResetModel(context.Background(), (*cdbm.InfrastructureProvider)(nil))
	require.NoError(t, err)
	// create Site table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Site)(nil))
	require.NoError(t, err)
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.InstanceType)(nil))
	require.NoError(t, err)
	// create SKU table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.SKU)(nil))
	require.NoError(t, err)
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Machine)(nil))
	require.NoError(t, err)
	// create ExpectedMachine table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.ExpectedMachine)(nil))
	require.NoError(t, err)
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.PendingExpectedMachine)(nil))
	require.NoError(t, err)
	// create User table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.User)(nil))
	require.NoError(t, err)
}

type testExpectedMachineReconcileContextKey struct{}

type testExpectedMachineReconcileHook struct {
	afterRead    func()
	beforeQuery  func(*bun.QueryEvent)
	beforeCommit func()
	rowID        uuid.UUID
	// snapshotRead makes afterRead wait for the deletion snapshot instead of a row read.
	snapshotRead bool
}

func (h *testExpectedMachineReconcileHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(testExpectedMachineReconcileContextKey{}) != h {
		return ctx
	}
	if h.beforeQuery != nil {
		h.beforeQuery(event)
	}
	if event.Operation() == "COMMIT" && h.beforeCommit != nil {
		h.beforeCommit()
	}
	return ctx
}

func (h *testExpectedMachineReconcileHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	// A hook bound to a row waits for that row's locked reload, not the page lookup that also names it.
	if h.rowID != uuid.Nil && (ctx.Value(testExpectedMachineReconcileContextKey{}) != h || !strings.Contains(event.Query, h.rowID.String()) || !strings.Contains(event.Query, "FOR UPDATE")) {
		return
	}
	// The deletion snapshot reads only IDs and `Updated` timestamps, so afterRead skips it unless `snapshotRead` is set.
	if h.afterRead == nil || event.Err != nil || event.Operation() != "SELECT" ||
		strings.HasPrefix(event.Query, "SELECT count(") || strings.HasPrefix(event.Query, `SELECT "em"."id", "em"."updated" FROM`) != h.snapshotRead ||
		!strings.Contains(event.Query, `FROM "expected_machine"`) {
		return
	}
	afterRead := h.afterRead
	h.afterRead = nil
	afterRead()
}

type testExpectedMachineBeforeDeleteHook struct {
	rowID        uuid.UUID
	beforeDelete func()
	fired        bool
	err          error
}

func (h *testExpectedMachineBeforeDeleteHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if !h.fired && event.Operation() == "DELETE" && strings.Contains(event.Query, `FROM "expected_machine"`) && strings.Contains(event.Query, h.rowID.String()) {
		h.fired = true
		if h.beforeDelete != nil {
			h.beforeDelete()
		}
	}
	return ctx
}

func (h *testExpectedMachineBeforeDeleteHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if event.Operation() == "DELETE" && strings.Contains(event.Query, `FROM "expected_machine"`) && strings.Contains(event.Query, h.rowID.String()) {
		h.err = event.Err
	}
}

type testExpectedMachineWriteHook struct {
	rowID       uuid.UUID
	beforeWrite func(context.Context)
	afterWrite  func(*bun.QueryEvent)
}

func (h *testExpectedMachineWriteHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if h.beforeWrite != nil && (event.Operation() == "INSERT" || event.Operation() == "UPDATE") &&
		strings.Contains(event.Query, `"expected_machine"`) && strings.Contains(event.Query, h.rowID.String()) {
		beforeWrite := h.beforeWrite
		h.beforeWrite = nil
		beforeWrite(ctx)
	}
	return ctx
}

func (h *testExpectedMachineWriteHook) AfterQuery(_ context.Context, event *bun.QueryEvent) {
	if h.afterWrite != nil && (event.Operation() == "INSERT" || event.Operation() == "UPDATE") &&
		strings.Contains(event.Query, `"expected_machine"`) && strings.Contains(event.Query, h.rowID.String()) {
		h.afterWrite(event)
	}
}

// testExpectedMachineRowLoadHook counts the rows the activity reads in full.
type testExpectedMachineRowLoadHook struct {
	rowsLoaded int64
	snapshots  int64
}

func (h *testExpectedMachineRowLoadHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

func (h *testExpectedMachineRowLoadHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(testExpectedMachineReconcileContextKey{}) != h || event.Err != nil || event.Operation() != "SELECT" ||
		!strings.Contains(event.Query, `FROM "expected_machine"`) {
		return
	}
	if strings.HasPrefix(event.Query, `SELECT "em"."id", "em"."updated" FROM`) {
		h.snapshots++
		return
	}
	if !strings.Contains(event.Query, `"em"."updated"`) {
		return
	}
	rows, err := event.Result.RowsAffected()
	if err == nil {
		h.rowsLoaded += rows
	}
}

func TestManageExpectedMachine_UpdateExpectedMachinesInDB(t *testing.T) {
	t.Run("pending batch recovery", testExpectedMachinePendingRecovery)

	ctx := context.Background()

	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	testExpectedMachineSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := cwu.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	// Build Sites
	st := cwu.TestBuildSite(t, dbSession, ip, "test-site", cdbm.SiteStatusRegistered, nil, ipu)
	st2 := cwu.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	st3 := cwu.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	st4 := cwu.TestBuildSite(t, dbSession, ip, "test-site-linked-machine", cdbm.SiteStatusRegistered, nil, ipu)

	// Build ExpectedMachine inventory that is paginated
	// Generate data for 34 ExpectedMachines reported from Site Agent while Cloud has 38 ExpectedMachines
	pagedExpectedMachines := []*cdbm.ExpectedMachine{}
	pagedInvIds := []string{}

	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	for i := 0; i < 38; i++ {
		emID := uuid.New()
		// Add labels to some machines to test label handling
		var labels map[string]string
		if i%5 == 0 {
			labels = map[string]string{
				"rack":     fmt.Sprintf("rack-%d", i/5),
				"position": fmt.Sprintf("pos-%d", i),
			}
		}
		em, cerr := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:        emID,
			SiteID:                   st.ID,
			BmcMacAddress:            fmt.Sprintf("00:11:22:33:44:%02d", i),
			ChassisSerialNumber:      fmt.Sprintf("SN-%d", i),
			SkuID:                    nil,
			FallbackDpuSerialNumbers: []string{fmt.Sprintf("DPU-%d", i)},
			Labels:                   labels,
			CreatedBy:                ipu.ID,
		})
		assert.NoError(t, cerr)

		// Update creation and update timestamp to be earlier than inventory processing interval
		_, uerr := dbSession.DB.Exec("UPDATE expected_machine SET created = ?, updated = ? WHERE id = ?",
			time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval*2)),
			time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval*2)),
			em.ID.String())
		assert.NoError(t, uerr)

		pagedExpectedMachines = append(pagedExpectedMachines, em)
		pagedInvIds = append(pagedInvIds, em.ID.String())
	}

	expectedMachinesToUpdate := []*cdbm.ExpectedMachine{}
	pagedCtrlExpectedMachines := []*corev1.ExpectedMachine{}

	for i := 0; i < 34; i++ {
		ctrlExpectedMachine := &corev1.ExpectedMachine{
			Id:                       &corev1.UUID{Value: pagedExpectedMachines[i].ID.String()},
			BmcMacAddress:            pagedExpectedMachines[i].BmcMacAddress,
			ChassisSerialNumber:      pagedExpectedMachines[i].ChassisSerialNumber,
			SkuId:                    pagedExpectedMachines[i].SkuID,
			FallbackDpuSerialNumbers: pagedExpectedMachines[i].FallbackDpuSerialNumbers,
		}

		// Add labels to controller expected machines
		if i%5 == 0 {
			ctrlExpectedMachine.Metadata = &corev1.Metadata{
				Labels: []*corev1.Label{
					{Key: "rack", Value: cutil.GetPtr(fmt.Sprintf("rack-%d", i/5))},
					{Key: "position", Value: cutil.GetPtr(fmt.Sprintf("pos-%d", i))},
				},
			}
		}

		// Have entries that need updates
		if i%3 == 0 {
			if i < 20 {
				ctrlExpectedMachine.BmcMacAddress = fmt.Sprintf("00:11:22:33:55:%02d", i) // Changed MAC
				expectedMachinesToUpdate = append(expectedMachinesToUpdate, pagedExpectedMachines[i])
			}
		}

		// Test label updates: add/modify labels for some machines
		switch i {
		case 1:
			// Add labels to a machine that didn't have them before
			ctrlExpectedMachine.Metadata = &corev1.Metadata{
				Labels: []*corev1.Label{
					{Key: "new-label", Value: cutil.GetPtr("new-value")},
				},
			}
			expectedMachinesToUpdate = append(expectedMachinesToUpdate, pagedExpectedMachines[i])
		case 5:
			// Modify existing labels
			ctrlExpectedMachine.Metadata = &corev1.Metadata{
				Labels: []*corev1.Label{
					{Key: "rack", Value: cutil.GetPtr(fmt.Sprintf("rack-updated-%d", i/5))},
					{Key: "position", Value: cutil.GetPtr(fmt.Sprintf("pos-%d", i))},
					{Key: "status", Value: cutil.GetPtr("active")},
				},
			}
			expectedMachinesToUpdate = append(expectedMachinesToUpdate, pagedExpectedMachines[i])
		case 10:
			// Remove labels (set to empty labels array)
			ctrlExpectedMachine.Metadata = &corev1.Metadata{
				Labels: []*corev1.Label{},
			}
			expectedMachinesToUpdate = append(expectedMachinesToUpdate, pagedExpectedMachines[i])
		case 15:
			// Remove labels (set metadata to nil)
			ctrlExpectedMachine.Metadata = nil
			expectedMachinesToUpdate = append(expectedMachinesToUpdate, pagedExpectedMachines[i])
		}

		pagedCtrlExpectedMachines = append(pagedCtrlExpectedMachines, ctrlExpectedMachine)
	}

	expectedMachinesToDelete := pagedExpectedMachines[34:38]

	tSiteClientPool := testTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx                      context.Context
		siteID                   uuid.UUID
		expectedMachineInventory *corev1.ExpectedMachineInventory
	}

	unsupportedNewID := uuid.New()

	tests := []struct {
		name                     string
		fields                   fields
		args                     args
		expectedMachinesToUpdate []*cdbm.ExpectedMachine
		expectedMachinesToDelete []*cdbm.ExpectedMachine
		unchangedID              uuid.UUID
		notCreatedID             uuid.UUID
		wantWarning              string
		wantInventoryStatus      string
		wantErr                  bool
	}{
		{
			name: "test ExpectedMachine inventory processing error, nil inventory",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:                      ctx,
				siteID:                   st.ID,
				expectedMachineInventory: nil,
			},
			wantErr: true,
		},
		{
			name: "test ExpectedMachine inventory processing error, non-existent Site",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: uuid.New(),
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					ExpectedMachines: []*corev1.ExpectedMachine{},
				},
			},
			wantErr: true,
		},
		{
			name: "test ExpectedMachine inventory processing, failed inventory status",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{},
					Timestamp:        timestamppb.Now(),
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_FAILED,
				},
			},
			unchangedID: pagedExpectedMachines[7].ID,
			wantErr:     false,
			wantWarning: "received failed inventory status from Site Agent, skipping inventory processing",
		},
		{
			name: "test ExpectedMachine inventory processing, unspecified inventory status",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:                      ctx,
				siteID:                   st.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{},
			},
			unchangedID:         pagedExpectedMachines[7].ID,
			wantWarning:         "received unsupported inventory status, skipping inventory processing",
			wantInventoryStatus: "INVENTORY_STATUS_UNSPECIFIED",
		},
		{
			name: "test ExpectedMachine inventory processing, unknown inventory status",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					InventoryStatus: corev1.InventoryStatus(99),
					ExpectedMachines: []*corev1.ExpectedMachine{
						{
							Id:                       &corev1.UUID{Value: pagedExpectedMachines[7].ID.String()},
							BmcMacAddress:            "00:11:22:33:66:07",
							ChassisSerialNumber:      pagedExpectedMachines[7].ChassisSerialNumber,
							FallbackDpuSerialNumbers: pagedExpectedMachines[7].FallbackDpuSerialNumbers,
						},
						{
							Id:                  &corev1.UUID{Value: unsupportedNewID.String()},
							BmcMacAddress:       "00:11:22:33:66:FF",
							ChassisSerialNumber: "SN-UNSUPPORTED",
						},
					},
				},
			},
			unchangedID:         pagedExpectedMachines[7].ID,
			wantWarning:         "received unsupported inventory status, skipping inventory processing",
			wantInventoryStatus: "99",
			notCreatedID:        unsupportedNewID,
		},
		{
			name: "test paged ExpectedMachine inventory processing, empty inventory",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{},
					Timestamp:        timestamppb.Now(),
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  0,
						PageSize:    25,
						TotalItems:  0,
						ItemIds:     []string{},
					},
				},
			},
		},
		{
			name: "test paged ExpectedMachine inventory processing, first page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					ExpectedMachines: pagedCtrlExpectedMachines[0:20],
					Timestamp:        timestamppb.Now(),
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  2,
						PageSize:    20,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			expectedMachinesToUpdate: expectedMachinesToUpdate,
			expectedMachinesToDelete: []*cdbm.ExpectedMachine{},
			unchangedID:              pagedExpectedMachines[7].ID,
		},
		{
			name: "test paged ExpectedMachine inventory processing, last page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					ExpectedMachines: pagedCtrlExpectedMachines[20:34],
					Timestamp:        timestamppb.Now(),
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 2,
						TotalPages:  2,
						PageSize:    20,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			expectedMachinesToUpdate: []*cdbm.ExpectedMachine{},
			expectedMachinesToDelete: expectedMachinesToDelete,
		},
		{
			name: "test non-paged ExpectedMachine inventory processing",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st3.ID,
				expectedMachineInventory: &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{
						{
							Id:                  &corev1.UUID{Value: uuid.New().String()},
							BmcMacAddress:       "00:11:22:33:44:FF",
							ChassisSerialNumber: "SN-NEW-1",
							SkuId:               nil,
							Metadata: &corev1.Metadata{
								Labels: []*corev1.Label{
									{Key: "environment", Value: cutil.GetPtr("test")},
									{Key: "datacenter", Value: cutil.GetPtr("dc1")},
								},
							},
						},
					},
					Timestamp:       timestamppb.Now(),
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				},
			},
			expectedMachinesToUpdate: []*cdbm.ExpectedMachine{},
			expectedMachinesToDelete: []*cdbm.ExpectedMachine{},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mei := ManageExpectedMachine{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tt.fields.siteClientPool,
			}

			cwu.TestInventoryAgeUpdatedTimestamp(tt.args.ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))

			var beforeUnchanged *cdbm.ExpectedMachine
			if tt.unchangedID != uuid.Nil {
				var err error
				beforeUnchanged, err = emDAO.Get(ctx, nil, tt.unchangedID, nil, false)
				require.NoError(t, err)
				require.Nil(t, beforeUnchanged.Labels)
				require.False(t, st.IsTimeWithinStaleInventoryThreshold(beforeUnchanged.Updated))
			}

			var logOutput bytes.Buffer
			if tt.wantWarning != "" {
				originalLogger := log.Logger
				log.Logger = zerolog.New(&logOutput).Level(zerolog.WarnLevel)
				t.Cleanup(func() { log.Logger = originalLogger })
			}

			err := mei.UpdateExpectedMachinesInDB(tt.args.ctx, tt.args.siteID, tt.args.expectedMachineInventory)
			assert.Equal(t, tt.wantErr, err != nil)

			if tt.wantWarning != "" {
				var warning map[string]any
				require.NoError(t, json.Unmarshal(logOutput.Bytes(), &warning))
				assert.Equal(t, "warn", warning["level"])
				assert.Equal(t, tt.wantWarning, warning["message"])
				assert.Equal(t, "UpdateExpectedMachinesInDB", warning["Activity"])
				assert.Equal(t, tt.args.siteID.String(), warning["Site ID"])
				if tt.wantInventoryStatus != "" {
					assert.Equal(t, tt.wantInventoryStatus, warning["inventory_status"])
				}
			}

			if tt.wantErr {
				return
			}

			// Verify updates by fetching all machines for the site
			emDAO := cdbm.NewExpectedMachineDAO(dbSession)
			filterInput := cdbm.ExpectedMachineFilterInput{SiteIDs: []uuid.UUID{tt.args.siteID}}
			allMachines, _, gerr := emDAO.GetAll(ctx, nil, filterInput, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
			assert.NoError(t, gerr)

			// Build a map of machines by ID for easy lookup
			machinesByID := map[uuid.UUID]*cdbm.ExpectedMachine{}
			for i := range allMachines {
				machinesByID[allMachines[i].ID] = &allMachines[i]
			}

			if tt.notCreatedID != uuid.Nil {
				assert.NotContains(t, machinesByID, tt.notCreatedID)
			}

			if beforeUnchanged != nil {
				unchanged := machinesByID[beforeUnchanged.ID]
				require.NotNil(t, unchanged)
				assert.Equal(t, beforeUnchanged, unchanged, "stored row must keep every field, including Updated")
			}

			for _, em := range tt.expectedMachinesToUpdate {
				updated := machinesByID[em.ID]
				assert.NotNil(t, updated, fmt.Sprintf("ExpectedMachine %v should exist", em.ID))
				// Find the corresponding controller machine
				var ctrlEM *corev1.ExpectedMachine
				for _, cem := range tt.args.expectedMachineInventory.ExpectedMachines {
					if cem.Id.Value == em.ID.String() {
						ctrlEM = cem
						break
					}
				}
				if ctrlEM != nil {
					assert.Equal(t, ctrlEM.BmcMacAddress, updated.BmcMacAddress,
						fmt.Sprintf("ExpectedMachine %v should have been updated", em.ID))

					// Verify labels are updated correctly
					var expectedLabels cdbm.Labels
					expectedLabels.FromProto(ctrlEM.Metadata.GetLabels())
					// Both nil and empty maps should be treated as equivalent (no labels)
					if len(expectedLabels) == 0 && len(updated.Labels) == 0 {
						// Both are effectively empty, which is correct
					} else {
						assert.Equal(t, expectedLabels, updated.Labels,
							fmt.Sprintf("ExpectedMachine %v labels should match", em.ID))
					}
				}
			}

			// Verify deletions
			for _, em := range tt.expectedMachinesToDelete {
				deleted := machinesByID[em.ID]
				assert.Nil(t, deleted, fmt.Sprintf("ExpectedMachine %v should have been deleted", em.ID))
			}

			// Verify newly created machines have correct labels
			for _, cem := range tt.args.expectedMachineInventory.ExpectedMachines {
				emID, perr := uuid.Parse(cem.Id.Value)
				assert.NoError(t, perr)
				created := machinesByID[emID]
				if created != nil {
					var expectedLabels cdbm.Labels
					expectedLabels.FromProto(cem.Metadata.GetLabels())
					// Both nil and empty maps should be treated as equivalent (no labels)
					if len(expectedLabels) == 0 && len(created.Labels) == 0 {
						// Both are effectively empty, which is correct
					} else {
						assert.Equal(t, expectedLabels, created.Labels,
							fmt.Sprintf("ExpectedMachine %v labels should match on creation", emID))
					}
				}
			}
		})
	}

	foreignMachine := cwu.TestBuildMachine(t, dbSession, ip.ID, st.ID, nil, cutil.GetPtr(false), cdbm.MachineStatusReady)
	for _, tc := range []struct {
		name                 string
		bmcMAC               string
		rejectedMachineID    string
		companionMachine     *cdbm.Machine
		updatedChassisSerial string
	}{
		{
			name:                 "defer association until the linked machine exists in REST",
			bmcMAC:               "00:11:22:33:77:01",
			rejectedMachineID:    "fm100p-predicted-host",
			updatedChassisSerial: "SN-LINKED-MACHINE",
		},
		{
			name:                 "foreign Site Machine cannot create or replace an association",
			bmcMAC:               "00:11:22:33:77:02",
			rejectedMachineID:    foreignMachine.ID,
			companionMachine:     cwu.TestBuildMachine(t, dbSession, ip.ID, st4.ID, nil, cutil.GetPtr(false), cdbm.MachineStatusReady),
			updatedChassisSerial: "SN-UPDATED-WITH-FOREIGN-LINK",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			emID := uuid.New()
			inventory := &corev1.ExpectedMachineInventory{
				ExpectedMachines: []*corev1.ExpectedMachine{
					{
						Id:                  &corev1.UUID{Value: emID.String()},
						BmcMacAddress:       tc.bmcMAC,
						ChassisSerialNumber: "SN-LINKED-MACHINE",
					},
				},
				LinkedMachines: []*corev1.LinkedExpectedMachine{
					{
						BmcMacAddress: tc.bmcMAC,
						MachineId:     &corev1.MachineId{Id: tc.rejectedMachineID},
					},
				},
				Timestamp:       timestamppb.Now(),
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			}
			var companionID uuid.UUID
			if tc.companionMachine != nil {
				companionID = uuid.New()
				inventory.ExpectedMachines = append(inventory.ExpectedMachines, &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: companionID.String()},
					BmcMacAddress:       "00:11:22:33:77:03",
					ChassisSerialNumber: "SN-SAME-SITE-COMPANION",
				})
				inventory.LinkedMachines = append(inventory.LinkedMachines, &corev1.LinkedExpectedMachine{
					BmcMacAddress: "00:11:22:33:77:03",
					MachineId:     &corev1.MachineId{Id: tc.companionMachine.ID},
				})
			}

			mei := ManageExpectedMachine{dbSession: dbSession}
			cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
			err := mei.UpdateExpectedMachinesInDB(ctx, st4.ID, inventory)
			require.NoError(t, err)

			reconciled, err := emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, emID, reconciled.ID)
			assert.Equal(t, st4.ID, reconciled.SiteID)
			assert.Equal(t, tc.bmcMAC, reconciled.BmcMacAddress)
			assert.Equal(t, "SN-LINKED-MACHINE", reconciled.ChassisSerialNumber)
			assert.Nil(t, reconciled.MachineID)
			if tc.companionMachine != nil {
				companion, err := emDAO.Get(ctx, nil, companionID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, st4.ID, companion.SiteID)
				assert.Equal(t, &tc.companionMachine.ID, companion.MachineID)
			}

			permanentMachine := cwu.TestBuildMachine(t, dbSession, ip.ID, st4.ID, nil, cutil.GetPtr(false), cdbm.MachineStatusReady)
			inventory.LinkedMachines[0].MachineId.Id = permanentMachine.ID

			cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
			err = mei.UpdateExpectedMachinesInDB(ctx, st4.ID, inventory)
			require.NoError(t, err)

			reconciled, err = emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, &permanentMachine.ID, reconciled.MachineID)

			inventory.LinkedMachines[0].MachineId.Id = tc.rejectedMachineID
			inventory.ExpectedMachines[0].ChassisSerialNumber = tc.updatedChassisSerial
			cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
			beforeRejectedLink, err := emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			err = mei.UpdateExpectedMachinesInDB(ctx, st4.ID, inventory)
			require.NoError(t, err)
			reconciled, err = emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, &permanentMachine.ID, reconciled.MachineID)
			assert.Equal(t, emID, reconciled.ID)
			assert.Equal(t, st4.ID, reconciled.SiteID)
			assert.Equal(t, tc.updatedChassisSerial, reconciled.ChassisSerialNumber)
			if tc.updatedChassisSerial == beforeRejectedLink.ChassisSerialNumber {
				assert.Equal(t, beforeRejectedLink.Updated, reconciled.Updated)
			} else {
				assert.True(t, reconciled.Updated.After(beforeRejectedLink.Updated))
			}
		})
	}

	for _, tc := range []struct {
		name     string
		existing bool
	}{
		{name: "exclusive Expected Inventory lock defers inventory creation"},
		{name: "exclusive Expected Inventory lock preserves an existing inventory row", existing: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			site := cwu.TestBuildSite(t, dbSession, ip, tc.name, cdbm.SiteStatusRegistered, nil, ipu)
			sku := cwu.TestBuildSku(t, dbSession, uuid.NewString(), site)
			machineID, companionID := uuid.New(), uuid.New()
			var before *cdbm.ExpectedMachine
			if tc.existing {
				_, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
					ExpectedMachineID: machineID, SiteID: site.ID, BmcMacAddress: "00:11:22:33:92:01",
					ChassisSerialNumber: "original", Name: cutil.GetPtr("original"), CreatedBy: ipu.ID,
				})
				require.NoError(t, err)
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
				before, err = emDAO.Get(ctx, nil, machineID, nil, false)
				require.NoError(t, err)
			}
			inventory := &corev1.ExpectedMachineInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				ExpectedMachines: []*corev1.ExpectedMachine{
					{
						Id: &corev1.UUID{Value: machineID.String()}, BmcMacAddress: "00:11:22:33:92:01",
						ChassisSerialNumber: "repeated-inventory-serial", SkuId: &sku.ID,
						Metadata: &corev1.Metadata{Name: "inventory-name"},
					},
					{
						Id: &corev1.UUID{Value: companionID.String()}, BmcMacAddress: "00:11:22:33:92:02",
						ChassisSerialNumber: "repeated-inventory-serial", SkuId: &sku.ID,
					},
				},
			}
			lockID := cdbm.ExpectedInventoryMutationLockID(site.ID)
			gateTx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer func() {
				rollbackErr := gateTx.Rollback()
				if rollbackErr != nil {
					require.ErrorIs(t, rollbackErr, sql.ErrTxDone)
				}
			}()
			require.NoError(t, gateTx.AcquireAdvisoryLock(ctx, lockID, false))
			gateReleased, prematureRowLock, probedSharedGate := false, false, false
			hook := &testExpectedMachineReconcileHook{
				beforeQuery: func(event *bun.QueryEvent) {
					// Release after the first item's rejected transaction so later
					// items can still reconcile in this same activity invocation.
					if !gateReleased && event.Operation() == "ROLLBACK" {
						gateReleased = true
						require.NoError(t, gateTx.Rollback())
						return
					}
					isSKURead := strings.Contains(event.Query, `FROM "sku"`)
					if !gateReleased && (isSKURead || strings.Contains(event.Query, "FOR UPDATE")) {
						prematureRowLock = true
					}
					if !gateReleased || !isSKURead || probedSharedGate {
						return
					}
					probedSharedGate = true
					probeTx, err := cdb.BeginTx(ctx, dbSession, nil)
					require.NoError(t, err)
					defer func() { require.NoError(t, probeTx.Rollback()) }()
					var sharedAcquired, exclusiveAcquired bool
					err = probeTx.GetBunTx().NewSelect().ColumnExpr("pg_try_advisory_xact_lock_shared(?)", lockID).Scan(ctx, &sharedAcquired)
					require.NoError(t, err)
					err = probeTx.GetBunTx().NewSelect().ColumnExpr("pg_try_advisory_xact_lock(?)", lockID).Scan(ctx, &exclusiveAcquired)
					require.NoError(t, err)
					require.True(t, sharedAcquired, "inventory must allow other ordinary writers")
					require.False(t, exclusiveAcquired, "inventory must hold its shared Expected Inventory lock before SKU and row locks")
				},
			}
			dbSession.DB.AddQueryHook(hook)
			var logOutput bytes.Buffer
			originalLogger := log.Logger
			log.Logger = zerolog.New(&logOutput).Level(zerolog.WarnLevel)
			t.Cleanup(func() { log.Logger = originalLogger })
			mei := ManageExpectedMachine{dbSession: dbSession}
			activityCtx := context.WithValue(ctx, testExpectedMachineReconcileContextKey{}, hook)
			require.NoError(t, mei.UpdateExpectedMachinesInDB(activityCtx, site.ID, inventory))
			require.True(t, gateReleased, "the first item's lock failure must roll back its transaction")
			require.False(t, prematureRowLock, "the Expected Inventory lock must precede SKU and Expected Machine row locks")
			require.True(t, probedSharedGate)
			require.Contains(t, logOutput.String(), `"level":"warn"`)
			require.Contains(t, logOutput.String(), "skipping ExpectedMachine after bounded Expected Inventory lock contention retries")
			require.Contains(t, logOutput.String(), cdb.ErrXactAdvisoryLockFailed.Error())
			require.Contains(t, logOutput.String(), machineID.String())
			stored, err := emDAO.Get(ctx, nil, machineID, nil, false)
			if tc.existing {
				require.NoError(t, err)
				require.Equal(t, before, stored)
			} else {
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			}
			companion, err := emDAO.Get(ctx, nil, companionID, nil, false)
			require.NoError(t, err, "one rejected item must not prevent later inventory writes")
			require.Equal(t, &sku.ID, companion.SkuID)

			// A later inventory retries the skipped item and still accepts repeated serials.
			probedSharedGate = false
			require.NoError(t, mei.UpdateExpectedMachinesInDB(activityCtx, site.ID, inventory))
			require.True(t, probedSharedGate, "the retried create or update must acquire the shared Expected Inventory lock")
			stored, err = emDAO.Get(ctx, nil, machineID, nil, false)
			require.NoError(t, err)
			require.Equal(t, companion.ChassisSerialNumber, stored.ChassisSerialNumber)
			require.Equal(t, &sku.ID, stored.SkuID)
			require.Equal(t, cutil.GetPtr("inventory-name"), stored.Name)
		})
	}

	for i, tc := range []struct {
		name         string
		existing     bool
		unchangedSKU bool
	}{
		{name: "foreign Site SKU defers inventory creation"},
		{name: "foreign Site SKU preserves the entire existing machine", existing: true},
		{name: "unchanged foreign Site SKU allows unrelated reconciliation", existing: true, unchangedSKU: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			site := cwu.TestBuildSite(t, dbSession, ip, tc.name, cdbm.SiteStatusRegistered, nil, ipu)
			foreignSKU := cwu.TestBuildSku(t, dbSession, uuid.NewString(), st)
			localSKU := cwu.TestBuildSku(t, dbSession, uuid.NewString(), site)
			machineID, companionID := uuid.New(), uuid.New()
			bmcMAC := fmt.Sprintf("00:11:22:33:91:%02d", i*2)
			var before *cdbm.ExpectedMachine
			if tc.existing {
				initialSKU := localSKU
				if tc.unchangedSKU {
					initialSKU = foreignSKU
				}
				_, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
					ExpectedMachineID:   machineID,
					SiteID:              site.ID,
					BmcMacAddress:       bmcMAC,
					ChassisSerialNumber: "SN-SKU-ATTACHMENT",
					SkuID:               &initialSKU.ID,
					BmcIpAddress:        cutil.GetPtr("192.0.2.91"),
					Name:                cutil.GetPtr("existing-name"),
					CreatedBy:           ipu.ID,
				})
				require.NoError(t, err)
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
				before, err = emDAO.Get(ctx, nil, machineID, nil, false)
				require.NoError(t, err)
			}
			inventory := &corev1.ExpectedMachineInventory{
				ExpectedMachines: []*corev1.ExpectedMachine{
					{
						Id:                  &corev1.UUID{Value: machineID.String()},
						BmcMacAddress:       bmcMAC,
						ChassisSerialNumber: "SN-SKU-ATTACHMENT",
						SkuId:               &foreignSKU.ID,
						Metadata:            &corev1.Metadata{Name: "inventory-name"},
					},
					{
						Id:                  &corev1.UUID{Value: companionID.String()},
						BmcMacAddress:       fmt.Sprintf("00:11:22:33:91:%02d", i*2+1),
						ChassisSerialNumber: "SN-SKU-COMPANION",
						SkuId:               &localSKU.ID,
					},
				},
				Timestamp:       timestamppb.Now(),
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			}
			probedSKU := false
			var lockError error
			if !tc.existing {
				hook := &testExpectedMachineWriteHook{
					rowID: companionID,
					beforeWrite: func(ctx context.Context) {
						probedSKU = true
						ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
						defer cancel()
						conn, err := dbSession.DB.DB.Conn(ctx)
						if err != nil {
							lockError = err
							return
						}
						defer func() { require.NoError(t, conn.Close()) }()
						var id string
						lockError = conn.QueryRowContext(ctx, "SELECT id FROM sku WHERE id = $1 FOR UPDATE NOWAIT", localSKU.ID).Scan(&id)
					},
				}
				dbSession.DB.AddQueryHook(hook)
			}
			mei := ManageExpectedMachine{dbSession: dbSession}
			require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory))
			if !tc.existing {
				require.True(t, probedSKU, "the lock probe must run before the companion INSERT")
				var pgErr *pgconn.PgError
				require.ErrorAs(t, lockError, &pgErr)
				assert.Equal(t, "55P03", pgErr.Code, "the attachment must hold the SKU lock before INSERT can acquire an FK lock")
			}

			stored, err := emDAO.Get(ctx, nil, machineID, nil, false)
			if tc.unchangedSKU {
				require.NoError(t, err)
				assert.Equal(t, &foreignSKU.ID, stored.SkuID)
				assert.Equal(t, cutil.GetPtr("inventory-name"), stored.Name)
				assert.Nil(t, stored.BmcIpAddress)
			} else if tc.existing {
				require.NoError(t, err)
				assert.Equal(t, before, stored, "a rejected SKU must not clear BMC IP or update metadata")
			} else {
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			}
			companion, err := emDAO.Get(ctx, nil, companionID, nil, false)
			require.NoError(t, err, "a rejected item must not prevent later inventory items from being saved")
			assert.Equal(t, site.ID, companion.SiteID)
			assert.Equal(t, &localSKU.ID, companion.SkuID)
			if tc.unchangedSKU {
				return
			}

			require.NoError(t, cdbm.NewSkuDAO(dbSession).Delete(ctx, nil, foreignSKU.ID))
			cwu.TestBuildSku(t, dbSession, foreignSKU.ID, site)
			require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory))
			stored, err = emDAO.Get(ctx, nil, machineID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, site.ID, stored.SiteID)
			assert.Equal(t, &foreignSKU.ID, stored.SkuID)
			assert.Equal(t, cutil.GetPtr("inventory-name"), stored.Name)
			assert.Nil(t, stored.BmcIpAddress)
		})
	}

	t.Run("load only the rows a page needs", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "page-scoped-site", cdbm.SiteStatusRegistered, nil, ipu)
		rows := []*cdbm.ExpectedMachine{}
		reported := []*corev1.ExpectedMachine{}
		for i := range 3 {
			row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
				ExpectedMachineID:   uuid.New(),
				SiteID:              site.ID,
				BmcMacAddress:       fmt.Sprintf("00:11:22:33:98:%02d", i),
				ChassisSerialNumber: fmt.Sprintf("SN-PAGE-SCOPED-%d", i),
				CreatedBy:           ipu.ID,
			})
			require.NoError(t, err)
			rows = append(rows, row)
			reported = append(reported, &corev1.ExpectedMachine{
				Id:                  &corev1.UUID{Value: row.ID.String()},
				BmcMacAddress:       row.BmcMacAddress,
				ChassisSerialNumber: row.ChassisSerialNumber,
			})
		}
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))

		// The Site reports the first two rows on one page each and no longer reports the third.
		unreported := rows[2]
		itemIDs := []string{rows[0].ID.String(), rows[1].ID.String()}
		hook := &testExpectedMachineRowLoadHook{}
		dbSession.DB.AddQueryHook(hook)
		activityCtx := context.WithValue(ctx, testExpectedMachineReconcileContextKey{}, hook)
		mei := ManageExpectedMachine{dbSession: dbSession}

		steps := []struct {
			name                  string
			page                  int32
			wantRowsLoaded        int64
			wantSnapshots         int64
			wantUnreportedDeleted bool
		}{
			{name: "a page before the last loads the row it reports", page: 1, wantRowsLoaded: 1},
			{name: "the last page deletes the unreported row without loading it", page: 2, wantRowsLoaded: 1, wantSnapshots: 1, wantUnreportedDeleted: true},
		}
		for _, step := range steps {
			t.Run(step.name, func(t *testing.T) {
				hook.rowsLoaded = 0
				hook.snapshots = 0
				require.NoError(t, mei.UpdateExpectedMachinesInDB(activityCtx, site.ID, &corev1.ExpectedMachineInventory{
					ExpectedMachines: reported[step.page-1 : step.page],
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage:    &corev1.InventoryPage{CurrentPage: step.page, TotalPages: 2, PageSize: 1, TotalItems: 2, ItemIds: itemIDs},
				}))
				assert.Equal(t, step.wantRowsLoaded, hook.rowsLoaded)
				assert.Equal(t, step.wantSnapshots, hook.snapshots)
				_, err := emDAO.Get(ctx, nil, unreported.ID, nil, false)
				if step.wantUnreportedDeleted {
					require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				} else {
					require.NoError(t, err)
				}
			})
		}
	})

	t.Run("API write after inventory read survives reconciliation", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "concurrent-update-site", cdbm.SiteStatusRegistered, nil, ipu)
		row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:01",
			ChassisSerialNumber: "SN-CONCURRENT",
			BmcIpAddress:        cutil.GetPtr("192.0.2.10"),
			Name:                cutil.GetPtr("original-name"),
			Description:         cutil.GetPtr("original-description"),
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))

		// Commit the API edit after the inventory read has cached the old row.
		var newer *cdbm.ExpectedMachine
		var writeErr error
		fired := false
		hook := &testExpectedMachineReconcileHook{afterRead: func() {
			fired = true
			newer, writeErr = emDAO.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
				ExpectedMachineID: row.ID,
				Name:              cutil.GetPtr("API-name"),
				Description:       cutil.GetPtr("API-description"),
			})
		}}
		dbSession.DB.AddQueryHook(hook)
		defer func() { hook.afterRead = nil }()
		inventory := &corev1.ExpectedMachineInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			ExpectedMachines: []*corev1.ExpectedMachine{{
				Id:                  &corev1.UUID{Value: row.ID.String()},
				BmcMacAddress:       row.BmcMacAddress,
				ChassisSerialNumber: row.ChassisSerialNumber,
				Metadata:            &corev1.Metadata{Name: "inventory-name", Description: "inventory-description"},
			}},
		}
		mei := ManageExpectedMachine{dbSession: dbSession}
		err = mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory)
		require.True(t, fired)
		require.NoError(t, writeErr)
		require.NoError(t, err)
		stored, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, newer, stored, "both API values and Updated must survive")

		// A later inventory can still replace the supplied metadata.
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
		err = mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		stored, err = emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, cutil.GetPtr("inventory-name"), stored.Name)
		assert.Equal(t, cutil.GetPtr("inventory-description"), stored.Description)
	})

	t.Run("API write after inventory read survives deletion", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "concurrent-delete-site", cdbm.SiteStatusRegistered, nil, ipu)
		row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:03",
			ChassisSerialNumber: "SN-CONCURRENT-DELETE",
			Name:                cutil.GetPtr("original-name"),
			Description:         cutil.GetPtr("original-description"),
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		companion, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:04",
			ChassisSerialNumber: "SN-UNCHANGED-DELETE",
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
		beforeRead, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		require.False(t, site.IsTimeWithinStaleInventoryThreshold(beforeRead.Updated))

		// Commit the API edit immediately before `DELETE` executes. An unlocked
		// version recheck followed by an unconditional delete would lose it.
		var newer *cdbm.ExpectedMachine
		var writeErr error
		hook := &testExpectedMachineBeforeDeleteHook{rowID: row.ID, beforeDelete: func() {
			newer, writeErr = emDAO.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
				ExpectedMachineID: row.ID,
				Name:              cutil.GetPtr("API-name"),
				Description:       cutil.GetPtr("API-description"),
			})
		}}
		dbSession.DB.AddQueryHook(hook)
		defer func() { hook.beforeDelete = nil }()
		inventory := &corev1.ExpectedMachineInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		}
		mei := ManageExpectedMachine{dbSession: dbSession}
		err = mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		require.True(t, hook.fired)
		require.NoError(t, hook.err)
		require.NoError(t, writeErr)
		require.True(t, newer.Updated.After(beforeRead.Updated))
		stored, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, newer, stored, "both API values and Updated must survive")
		_, err = emDAO.Get(ctx, nil, companion.ID, nil, false)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})

	t.Run("API write after the deletion snapshot survives deletion", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "edit-after-snapshot-site", cdbm.SiteStatusRegistered, nil, ipu)
		row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:07",
			ChassisSerialNumber: "SN-EDIT-AFTER-SNAPSHOT",
			Name:                cutil.GetPtr("original-name"),
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		reported, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:08",
			ChassisSerialNumber: "SN-STILL-REPORTED",
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
		beforeEdit, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)

		// Commit the API edit after the page lookup, which follows the deletion snapshot.
		// The edit is already older than the inventory interval, so only its changed
		// `Updated` value keeps the row.
		editedAt := beforeEdit.Updated.Add(time.Second)
		require.False(t, site.IsTimeWithinStaleInventoryThreshold(editedAt))
		var writeErr error
		fired := false
		hook := &testExpectedMachineReconcileHook{afterRead: func() {
			fired = true
			_, writeErr = dbSession.DB.NewUpdate().Model((*cdbm.ExpectedMachine)(nil)).
				Set("name = ?", "API-name").Set("updated = ?", editedAt).Where("id = ?", row.ID).Exec(ctx)
		}}
		dbSession.DB.AddQueryHook(hook)
		defer func() { hook.afterRead = nil }()
		deleteHook := &testExpectedMachineBeforeDeleteHook{rowID: row.ID}
		dbSession.DB.AddQueryHook(deleteHook)
		mei := ManageExpectedMachine{dbSession: dbSession}
		require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, &corev1.ExpectedMachineInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			ExpectedMachines: []*corev1.ExpectedMachine{{
				Id:                  &corev1.UUID{Value: reported.ID.String()},
				BmcMacAddress:       reported.BmcMacAddress,
				ChassisSerialNumber: reported.ChassisSerialNumber,
			}},
		}))
		require.True(t, fired)
		require.NoError(t, writeErr)
		require.True(t, deleteHook.fired)
		stored, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, cutil.GetPtr("API-name"), stored.Name)
	})

	t.Run("delete failure allows other deletions and retries on later inventory", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "failed-delete-site", cdbm.SiteStatusRegistered, nil, ipu)
		row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:05",
			ChassisSerialNumber: "SN-FAILED-DELETE",
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		companion, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:06",
			ChassisSerialNumber: "SN-CONTINUE-DELETE",
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
		// The sweep visits rows in `created` order, so process the failing row first.
		_, err = dbSession.DB.NewUpdate().Model((*cdbm.ExpectedMachine)(nil)).
			Set("created = ?", companion.Created.Add(-time.Hour)).Where("id = ?", row.ID).Exec(ctx)
		require.NoError(t, err)
		rows, _, err := emDAO.GetAll(ctx, nil, cdbm.ExpectedMachineFilterInput{SiteIDs: []uuid.UUID{site.ID}}, cdbp.PageInput{}, nil)
		require.NoError(t, err)
		require.Len(t, rows, 2)
		require.Equal(t, row.ID, rows[0].ID)
		require.Equal(t, companion.ID, rows[1].ID)

		_, err = dbSession.DB.ExecContext(ctx, `CREATE FUNCTION fail_expected_machine_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected database failure'; END $$`)
		require.NoError(t, err)
		defer func() {
			_, cleanupErr := dbSession.DB.ExecContext(ctx, "DROP FUNCTION fail_expected_machine_delete() CASCADE")
			require.NoError(t, cleanupErr)
		}()
		_, err = dbSession.DB.ExecContext(ctx, fmt.Sprintf("CREATE TRIGGER fail_delete BEFORE DELETE ON expected_machine FOR EACH ROW WHEN (OLD.id = '%s') EXECUTE FUNCTION fail_expected_machine_delete()", row.ID))
		require.NoError(t, err)
		deleted, err := emDAO.DeleteIfUnchanged(ctx, nil, row.ID, rows[0].Updated)
		require.False(t, deleted)
		require.ErrorContains(t, err, "injected database failure")
		hook := &testExpectedMachineBeforeDeleteHook{rowID: row.ID}
		dbSession.DB.AddQueryHook(hook)
		inventory := &corev1.ExpectedMachineInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS}
		mei := ManageExpectedMachine{dbSession: dbSession}
		require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory))
		require.True(t, hook.fired)
		require.ErrorContains(t, hook.err, "injected database failure")
		stored, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, &rows[0], stored)
		_, err = emDAO.Get(ctx, nil, companion.ID, nil, false)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)

		// A later inventory retries the row once the database accepts writes.
		_, err = dbSession.DB.ExecContext(ctx, "DROP TRIGGER fail_delete ON expected_machine")
		require.NoError(t, err)
		require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory))
		_, err = emDAO.Get(ctx, nil, row.ID, nil, false)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})

	t.Run("row lock protects reconciliation through commit", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
		defer cancel()
		site := cwu.TestBuildSite(t, dbSession, ip, "locked-update-site", cdbm.SiteStatusRegistered, nil, ipu)
		row, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       "00:11:22:33:99:02",
			ChassisSerialNumber: "SN-LOCKED",
			BmcIpAddress:        cutil.GetPtr("192.0.2.10"),
			Name:                cutil.GetPtr("original-name"),
			Description:         cutil.GetPtr("original-description"),
			CreatedBy:           ipu.ID,
		})
		require.NoError(t, err)
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))

		readReached, commitReached := make(chan struct{}), make(chan struct{})
		continueRead, continueCommit := make(chan struct{}), make(chan struct{})
		releaseRead := sync.OnceFunc(func() { close(continueRead) })
		releaseCommit := sync.OnceFunc(func() { close(continueCommit) })
		var workers sync.WaitGroup
		defer func() {
			releaseRead()
			releaseCommit()
			cancel()
			workers.Wait()
		}()
		hook := &testExpectedMachineReconcileHook{
			rowID: row.ID,
			afterRead: func() {
				close(readReached)
				select {
				case <-continueRead:
				case <-ctx.Done():
				}
			},
			beforeCommit: func() {
				close(commitReached)
				select {
				case <-continueCommit:
				case <-ctx.Done():
				}
			},
		}
		dbSession.DB.AddQueryHook(hook)
		inventory := &corev1.ExpectedMachineInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			ExpectedMachines: []*corev1.ExpectedMachine{{
				Id:                  &corev1.UUID{Value: row.ID.String()},
				BmcMacAddress:       row.BmcMacAddress,
				ChassisSerialNumber: row.ChassisSerialNumber,
				Metadata:            &corev1.Metadata{Name: "inventory-name", Description: "inventory-description"},
			}},
		}
		mei := ManageExpectedMachine{dbSession: dbSession}
		var activityErr, writerErr error
		workers.Go(func() {
			activityErr = mei.UpdateExpectedMachinesInDB(context.WithValue(ctx, testExpectedMachineReconcileContextKey{}, hook), site.ID, inventory)
		})
		select {
		case <-readReached:
		case <-ctx.Done():
			t.Fatal("activity did not reach its row reload: ", ctx.Err())
		}

		assertRowLocked := func(locked bool) {
			t.Helper()
			conn, err := dbSession.DB.DB.Conn(ctx)
			require.NoError(t, err)
			defer func() { require.NoError(t, conn.Close()) }()
			var id uuid.UUID
			err = conn.QueryRowContext(ctx, "SELECT id FROM expected_machine WHERE id = $1 FOR UPDATE NOWAIT", row.ID).Scan(&id)
			if locked {
				var pgErr *pgconn.PgError
				require.ErrorAs(t, err, &pgErr)
				require.Equal(t, "55P03", pgErr.Code, "reconciliation must retain its row lock")
				return
			}
			require.NoError(t, err)
			require.Equal(t, row.ID, id)
		}
		// The activity is the only writer so this probe identifies its row lock.
		assertRowLocked(true)

		writerReady := make(chan struct{})
		workers.Go(func() {
			writerErr = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
				close(writerReady)
				_, err := emDAO.Update(ctx, tx, cdbm.ExpectedMachineUpdateInput{
					ExpectedMachineID: row.ID,
					Name:              cutil.GetPtr("API-name"),
				})
				return err
			})
		})
		select {
		case <-writerReady:
		case <-ctx.Done():
			t.Fatal("API writer did not start: ", ctx.Err())
		}

		releaseRead()
		select {
		case <-commitReached:
		case <-ctx.Done():
			t.Fatal("activity did not reach commit: ", ctx.Err())
		}
		// The row remains excluded after both the BMC clear and metadata write.
		assertRowLocked(true)
		releaseCommit()
		workers.Wait()
		require.NoError(t, activityErr)
		require.NoError(t, writerErr)
		assertRowLocked(false)
		stored, err := emDAO.Get(ctx, nil, row.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, cutil.GetPtr("API-name"), stored.Name)
		assert.Equal(t, cutil.GetPtr("inventory-description"), stored.Description)
		assert.Nil(t, stored.BmcIpAddress)
	})

	t.Run("sync supplied fields and preserve Cloud metadata", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "snapshot-site", cdbm.SiteStatusRegistered, nil, ipu)
		id := uuid.New()
		sku := cwu.TestBuildSku(t, dbSession, "snapshot-sku", site)
		machine := cwu.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(false), cdbm.MachineStatusReady)
		mei := ManageExpectedMachine{dbSession: dbSession}
		cases := []struct {
			name            string
			prepare         func(t *testing.T)
			reported        *corev1.ExpectedMachine
			want            cdbm.ExpectedMachine
			linkedMachineID *string
		}{
			{
				name:            "create supplied Core fields",
				linkedMachineID: &machine.ID,
				reported: &corev1.ExpectedMachine{
					BmcIpAddress:    cutil.GetPtr("192.0.2.10"),
					BmcIpAllocation: corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_FIXED.Enum(),
					RackId:          &corev1.RackId{Id: "initial-rack"},
					ServerName:      cutil.GetPtr("initial-server"),
					Metadata: &corev1.Metadata{
						Name:        "initial-name",
						Description: "initial-description",
						Labels: []*corev1.Label{
							{Key: "model", Value: cutil.GetPtr("initial-model")},
						},
					},
					SkuId:                    &sku.ID,
					FallbackDpuSerialNumbers: []string{"DPU-1", "DPU-2"},
					IsDpfEnabled:             cutil.GetPtr(true),
					DpuMode:                  cutil.GetPtr(corev1.DpuMode_NO_DPU),
					BmcRetainCredentials:     cutil.GetPtr(true),
					HostLifecycleProfile:     &corev1.HostLifecycleProfile{DisableLockdown: cutil.GetPtr(true)},
				},
				want: cdbm.ExpectedMachine{
					Interfaces:               []cdbm.ExpectedMachineInterface{},
					BmcIpAddress:             cutil.GetPtr("192.0.2.10"),
					BmcIpAllocation:          cutil.GetPtr(cdbm.ExpectedMachineBmcIPAllocationFixed),
					RackID:                   cutil.GetPtr("initial-rack"),
					Name:                     cutil.GetPtr("initial-name"),
					Description:              cutil.GetPtr("initial-description"),
					ServerName:               cutil.GetPtr("initial-server"),
					Labels:                   cdbm.Labels{"model": "initial-model"},
					SkuID:                    &sku.ID,
					MachineID:                &machine.ID,
					FallbackDpuSerialNumbers: []string{"DPU-1", "DPU-2"},
					IsDpfEnabled:             cutil.GetPtr(true),
					DpuPolicy:                cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyIgnore),
					RetainBmcCredentials:     cutil.GetPtr(true),
					HostLifecycleProfile:     cdbm.HostLifecycleProfile{DisableLockdown: cutil.GetPtr(true)},
				},
			},
		}
		for _, field := range []struct {
			name  string
			apply func(*corev1.ExpectedMachine, *cdbm.ExpectedMachine)
		}{
			{"rack", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.RackId.Id = "updated-rack"
				want.RackID = cutil.GetPtr("updated-rack")
			}},
			{"name", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.Metadata.Name = "updated-name"
				reported.Metadata.Description = ""
				want.Name = cutil.GetPtr("updated-name")
			}},
			{"description", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.Metadata.Name = ""
				reported.Metadata.Description = "updated-description"
				want.Description = cutil.GetPtr("updated-description")
			}},
			{"server name", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.ServerName = cutil.GetPtr("updated-server")
				want.ServerName = cutil.GetPtr("updated-server")
			}},
			{"DPU policy", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.DpuMode = cutil.GetPtr(corev1.DpuMode_NIC_MODE)
				want.DpuPolicy = cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyNic)
			}},
			// A future policy without an address must not invalidate the
			// stored Fixed assignment or hide the server rename.
			{"server name with an unrecognized BMC allocation", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.BmcIpAllocation = corev1.BmcIpAllocationType(99).Enum()
				reported.BmcIpAddress = nil
				reported.ServerName = cutil.GetPtr("renamed-server")
				want.ServerName = cutil.GetPtr("renamed-server")
			}},
			// Dropping the explicit Fixed policy does not remove the BMC address.
			{"BMC allocation to inferred", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.BmcIpAllocation = nil
				reported.BmcIpAddress = want.BmcIpAddress
				want.BmcIpAllocation = nil
			}},
			{"BMC allocation to explicit Dynamic", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.BmcIpAllocation = corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_DYNAMIC.Enum()
				reported.BmcIpAddress = nil
				want.BmcIpAllocation = cutil.GetPtr(cdbm.ExpectedMachineBmcIPAllocationDynamic)
				want.BmcIpAddress = nil
			}},
			// The allocation policy alone must be enough to trigger a write.
			{"BMC allocation from Dynamic to Preserved", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.BmcIpAllocation = corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_PRESERVED.Enum()
				want.BmcIpAllocation = cutil.GetPtr(cdbm.ExpectedMachineBmcIPAllocationPreserved)
			}},
			{"DPF setting", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.IsDpfEnabled = cutil.GetPtr(false)
				want.IsDpfEnabled = cutil.GetPtr(false)
			}},
			// Core omits bmc_retain_credentials when it is false.
			{"BMC credential retention", func(reported *corev1.ExpectedMachine, want *cdbm.ExpectedMachine) {
				reported.BmcRetainCredentials = nil
				want.RetainBmcCredentials = cutil.GetPtr(false)
			}},
		} {
			next := cases[len(cases)-1]
			next.name = "replace only " + field.name
			next.reported = proto.Clone(next.reported).(*corev1.ExpectedMachine)
			field.apply(next.reported, &next.want)
			cases = append(cases, next)
		}

		lifecycleUpdate := cases[len(cases)-1]
		lifecycleUpdate.name = "replace only the lifecycle profile"
		lifecycleUpdate.reported = proto.Clone(cases[len(cases)-1].reported).(*corev1.ExpectedMachine)
		lifecycleUpdate.reported.HostLifecycleProfile.DisableLockdown = cutil.GetPtr(false)
		lifecycleUpdate.want.HostLifecycleProfile.DisableLockdown = cutil.GetPtr(false)
		cases = append(cases, lifecycleUpdate)

		clearedServerName := lifecycleUpdate
		clearedServerName.name = "clear only the server name"
		clearedServerName.reported = proto.Clone(lifecycleUpdate.reported).(*corev1.ExpectedMachine)
		clearedServerName.reported.ServerName = nil
		clearedServerName.want.ServerName = nil
		cases = append(cases, clearedServerName)

		preserved := clearedServerName
		preserved.name = "preserve Cloud metadata when Core omits it"
		preserved.reported = &corev1.ExpectedMachine{Metadata: &corev1.Metadata{Labels: []*corev1.Label{
			{Key: "model", Value: cutil.GetPtr("updated-model-label")},
		}}}
		preserved.want.Name = cutil.GetPtr("Cloud-name")
		preserved.want.Description = cutil.GetPtr("Cloud-description")
		preserved.want.RackID = cutil.GetPtr("Cloud-rack")
		preserved.want.Manufacturer = cutil.GetPtr("Cloud-manufacturer")
		preserved.want.Model = cutil.GetPtr("Cloud-model")
		preserved.want.SlotID = cutil.GetPtr(int32(3))
		preserved.want.TrayIdx = cutil.GetPtr(int32(4))
		preserved.want.HostID = cutil.GetPtr(int32(5))
		preserved.want.Labels = cdbm.Labels{"model": "updated-model-label"}
		// Core omits dpu_mode for Manage, so a stored Nic reconciles to Inherit.
		preserved.want.DpuPolicy = cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyInherit)
		preserved.linkedMachineID = nil
		preserved.want.BmcIpAddress = nil
		preserved.want.BmcIpAllocation = nil
		preserved.prepare = func(t *testing.T) {
			_, err := emDAO.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
				ExpectedMachineID: id,
				Name:              preserved.want.Name,
				Description:       preserved.want.Description,
				RackID:            preserved.want.RackID,
				Manufacturer:      preserved.want.Manufacturer,
				Model:             preserved.want.Model,
				SlotID:            preserved.want.SlotID,
				TrayIdx:           preserved.want.TrayIdx,
				HostID:            preserved.want.HostID,
			})
			require.NoError(t, err)
		}
		cases = append(cases, preserved)

		withoutLabels := preserved
		withoutLabels.name = "clear omitted labels without clearing Cloud metadata"
		withoutLabels.prepare = nil
		withoutLabels.reported = &corev1.ExpectedMachine{}
		withoutLabels.want.Labels = cdbm.Labels{}
		cases = append(cases, withoutLabels)

		// A pre-migration NULL row already means Inherit, so it is left alone.
		nullPolicy := withoutLabels
		nullPolicy.name = "keep a NULL dpu policy when Core omits dpu_mode"
		nullPolicy.want.DpuPolicy = nil
		nullPolicy.prepare = func(t *testing.T) {
			_, err := dbSession.DB.NewUpdate().Model((*cdbm.ExpectedMachine)(nil)).
				Set("dpu_policy = NULL").
				Where("id = ?", id).
				Exec(ctx)
			require.NoError(t, err)
		}
		cases = append(cases, nullPolicy)

		var created time.Time
		createdBy := site.ID
		for i, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				if i > 0 {
					_, err := emDAO.Get(ctx, nil, id, nil, false)
					require.NoError(t, err, "the preceding snapshot must already exist")
				}
				if tc.prepare != nil {
					tc.prepare(t)
				}
				tc.reported.Id = &corev1.UUID{Value: id.String()}
				tc.reported.BmcMacAddress = "00:11:22:33:88:01"
				tc.reported.ChassisSerialNumber = "SN-SNAPSHOT"
				inventory := &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{tc.reported},
					InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				}
				if tc.linkedMachineID != nil {
					inventory.LinkedMachines = []*corev1.LinkedExpectedMachine{{
						BmcMacAddress: tc.reported.BmcMacAddress,
						MachineId:     &corev1.MachineId{Id: *tc.linkedMachineID},
					}}
				}
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
				err := mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory)
				require.NoError(t, err)
				stored, err := emDAO.Get(ctx, nil, id, nil, false)
				require.NoError(t, err)
				if created.IsZero() {
					created = stored.Created
				}
				tc.want.ID = id
				tc.want.SiteID = site.ID
				tc.want.BmcMacAddress = tc.reported.BmcMacAddress
				tc.want.ChassisSerialNumber = tc.reported.ChassisSerialNumber
				tc.want.Created = created
				tc.want.CreatedBy = createdBy
				tc.want.Updated = stored.Updated
				assert.Equal(t, tc.want, *stored)

				// Repeating an aged snapshot must not refresh `Updated`.
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
				beforeRepeat, err := emDAO.Get(ctx, nil, id, nil, false)
				require.NoError(t, err)
				err = mei.UpdateExpectedMachinesInDB(ctx, site.ID, inventory)
				require.NoError(t, err)
				afterRepeat, err := emDAO.Get(ctx, nil, id, nil, false)
				require.NoError(t, err)
				assert.Equal(t, beforeRepeat.Updated, afterRepeat.Updated)

				// Subsequent snapshots must preserve the Cloud creator.
				createdBy = ipu.ID
				_, err = dbSession.DB.Exec("UPDATE expected_machine SET created_by = ? WHERE id = ?", createdBy, id)
				require.NoError(t, err)
			})
		}
	})

	t.Run("interface inventory lifecycle", func(t *testing.T) {
		site := cwu.TestBuildSite(t, dbSession, ip, "test-site-interfaces", cdbm.SiteStatusRegistered, nil, ipu)
		emID := uuid.New()
		initial := []cdbm.ExpectedMachineInterface{{
			MacAddress: cutil.GetPtr("02:00:00:00:00:09"), NicType: cutil.GetPtr("CX9"), FixedIP: cutil.GetPtr("192.0.2.9"),
			FixedMask: cutil.GetPtr("255.255.255.0"), FixedGateway: cutil.GetPtr("192.0.2.1"), Primary: cutil.GetPtr(true),
			NetworkSegmentType: cutil.GetPtr(cdbm.ExpectedInterfaceNetworkSegmentTypeHostInband),
			Role:               cutil.GetPtr(cdbm.ExpectedInterfaceRoleHost), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
		}, {
			MacAddress: cutil.GetPtr("02:00:00:00:00:20"), FixedIP: cutil.GetPtr("198.51.100.20"),
			Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuLoopback), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
		}, {
			MacAddress: cutil.GetPtr("02:00:00:00:00:21"),
			Role:       cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuOs), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationDynamic),
		}}
		// A policy-only edit must refresh an existing row even when every
		// identifier and address stays unchanged.
		policyChanged := append([]cdbm.ExpectedMachineInterface(nil), initial...)
		policyChanged[2].IPAllocation = cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved)
		changed := []cdbm.ExpectedMachineInterface{{
			MacAddress: cutil.GetPtr("02:00:00:00:00:09"), NicType: cutil.GetPtr("CX9"), FixedIP: cutil.GetPtr("192.0.2.10"),
		}}
		steps := []struct {
			name     string
			reported []cdbm.ExpectedMachineInterface
			want     []cdbm.ExpectedMachineInterface
			ageRow   bool
		}{
			{name: "import from Core", reported: initial, want: initial},
			{name: "recent write survives stale inventory", reported: changed, want: initial},
			{name: "policy-only change", reported: policyChanged, want: policyChanged, ageRow: true},
			{name: "interface-only change", reported: changed, want: changed, ageRow: true},
			{name: "Core clears interfaces", want: []cdbm.ExpectedMachineInterface{}, ageRow: true},
		}
		for _, step := range steps {
			t.Run(step.name, func(t *testing.T) {
				if step.ageRow {
					cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
				}
				reported := &corev1.ExpectedMachine{
					Id: &corev1.UUID{Value: emID.String()}, BmcMacAddress: "02:00:00:00:01:09",
					ChassisSerialNumber: "INTERFACE-SN-1",
				}
				for _, expectedInterface := range step.reported {
					reported.HostNics = append(reported.HostNics, expectedInterface.ToProto())
				}
				mei := ManageExpectedMachine{dbSession: dbSession}
				require.NoError(t, mei.UpdateExpectedMachinesInDB(ctx, site.ID, &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{reported},
					Timestamp:        timestamppb.Now(), InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				}))
				stored, err := emDAO.Get(ctx, nil, emID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, step.want, stored.Interfaces)
			})
		}
	})

	// Inventory collected before a provider edit must not undo it. ExpectedMachine
	// covers the freshness gate shared by inventory activities.
	t.Run("respect the stale inventory threshold", func(t *testing.T) {
		testCases := []struct {
			name         string
			writtenAgo   time.Duration
			wantSerial   string
			wantLabelSet bool
		}{
			{
				name:         "a recently written ExpectedMachine keeps its stored values",
				writtenAgo:   time.Second,
				wantSerial:   "SET-THROUGH-API",
				wantLabelSet: true,
			},
			{
				name:       "an ExpectedMachine untouched for longer than the interval takes the reported values",
				writtenAgo: 2 * cutil.DefaultInventoryReceiptInterval,
				wantSerial: "REPORTED-BY-SITE",
			},
		}

		for _, tc := range testCases {
			t.Run(tc.name, func(t *testing.T) {
				ctx := context.Background()

				dbSession := testExpectedMachineInitDB(t)
				defer dbSession.Close()
				testExpectedMachineSetupSchema(t, dbSession)

				ipOrg := "test-provider-org"
				ipu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, []string{"FORGE_PROVIDER_ADMIN"})
				ip := cwu.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)
				st := cwu.TestBuildSite(t, dbSession, ip, "test-site-stale", cdbm.SiteStatusRegistered, nil, ipu)

				emDAO := cdbm.NewExpectedMachineDAO(dbSession)
				emID := uuid.New()
				_, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
					ExpectedMachineID:   emID,
					SiteID:              st.ID,
					BmcMacAddress:       "00:11:22:33:99:01",
					ChassisSerialNumber: "SET-THROUGH-API",
					Labels:              map[string]string{"owner": "provider"},
					CreatedBy:           ipu.ID,
				})
				require.NoError(t, err)

				_, err = dbSession.DB.NewUpdate().
					Model((*cdbm.ExpectedMachine)(nil)).
					Set("updated = ?", time.Now().Add(-tc.writtenAgo)).
					Where("id = ?", emID).
					Exec(ctx)
				require.NoError(t, err)

				mei := ManageExpectedMachine{dbSession: dbSession}
				err = mei.UpdateExpectedMachinesInDB(ctx, st.ID, &corev1.ExpectedMachineInventory{
					ExpectedMachines: []*corev1.ExpectedMachine{{
						Id:                  &corev1.UUID{Value: emID.String()},
						BmcMacAddress:       "00:11:22:33:99:01",
						ChassisSerialNumber: "REPORTED-BY-SITE",
					}},
					Timestamp:       timestamppb.Now(),
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				})
				require.NoError(t, err)

				got, err := emDAO.Get(ctx, nil, emID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, tc.wantSerial, got.ChassisSerialNumber)
				if tc.wantLabelSet {
					assert.Equal(t, cdbm.Labels{"owner": "provider"}, got.Labels, "a deferred update must leave labels alone")
				}
			})
		}
	})

	t.Run("reconcile BMC IP addresses", func(t *testing.T) {
		ctx := context.Background()

		dbSession := testExpectedMachineInitDB(t)
		defer dbSession.Close()

		testExpectedMachineSetupSchema(t, dbSession)

		ipOrg := "test-provider-org"
		ipRoles := []string{"FORGE_PROVIDER_ADMIN"}
		ipu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
		ip := cwu.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)
		st := cwu.TestBuildSite(t, dbSession, ip, "test-site-bmc-ip", cdbm.SiteStatusRegistered, nil, ipu)

		type existingMachineCase struct {
			name          string
			initialBmcIP  *string
			reportedBmcIP *string
		}

		tests := []existingMachineCase{
			{
				name:          "set previously unset BMC IP address",
				initialBmcIP:  nil,
				reportedBmcIP: cutil.GetPtr("192.0.2.10"),
			},
			{
				name:          "change existing BMC IP address",
				initialBmcIP:  cutil.GetPtr("192.0.2.20"),
				reportedBmcIP: cutil.GetPtr("192.0.2.21"),
			},
			{
				name:          "clear existing BMC IP address",
				initialBmcIP:  cutil.GetPtr("192.0.2.30"),
				reportedBmcIP: nil,
			},
		}

		emDAO := cdbm.NewExpectedMachineDAO(dbSession)
		existingIDs := make([]uuid.UUID, len(tests))
		reportedMachines := make([]*corev1.ExpectedMachine, 0, len(tests)+1)
		preservedName := "preserve-this-name"
		for i, tt := range tests {
			emID := uuid.New()
			existingIDs[i] = emID
			bmcMAC := fmt.Sprintf("00:11:22:33:66:%02d", i)
			chassisSerialNumber := fmt.Sprintf("BMC-IP-SN-%d", i)
			_, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
				ExpectedMachineID:   emID,
				SiteID:              st.ID,
				BmcMacAddress:       bmcMAC,
				ChassisSerialNumber: chassisSerialNumber,
				BmcIpAddress:        tt.initialBmcIP,
				Name:                &preservedName,
				CreatedBy:           ipu.ID,
			})
			require.NoError(t, err)

			reportedMachines = append(reportedMachines, &corev1.ExpectedMachine{
				Id:                  &corev1.UUID{Value: emID.String()},
				BmcMacAddress:       bmcMAC,
				ChassisSerialNumber: chassisSerialNumber,
				BmcIpAddress:        tt.reportedBmcIP,
			})
		}

		createdID := uuid.New()
		createdBmcIP := "192.0.2.40"
		reportedMachines = append(reportedMachines, &corev1.ExpectedMachine{
			Id:                  &corev1.UUID{Value: createdID.String()},
			BmcMacAddress:       "00:11:22:33:66:03",
			ChassisSerialNumber: "BMC-IP-SN-3",
			BmcIpAddress:        &createdBmcIP,
		})

		mei := ManageExpectedMachine{dbSession: dbSession}
		cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
		err := mei.UpdateExpectedMachinesInDB(ctx, st.ID, &corev1.ExpectedMachineInventory{
			ExpectedMachines: reportedMachines,
			Timestamp:        timestamppb.Now(),
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		})
		require.NoError(t, err)

		for i, tt := range tests {
			t.Run(tt.name, func(t *testing.T) {
				updated, err := emDAO.Get(ctx, nil, existingIDs[i], nil, false)
				require.NoError(t, err)
				assert.Equal(t, tt.reportedBmcIP, updated.BmcIpAddress)
				assert.Equal(t, &preservedName, updated.Name, "reconciling the BMC IP must preserve unrelated fields")
			})
		}

		created, err := emDAO.Get(ctx, nil, createdID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, &createdBmcIP, created.BmcIpAddress)

		t.Run("rolls back a clear when the accompanying update fails", func(t *testing.T) {
			emID := uuid.New()
			originalBmcIP := "192.0.2.50"
			_, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
				ExpectedMachineID:   emID,
				SiteID:              st.ID,
				BmcMacAddress:       "00:11:22:33:66:04",
				ChassisSerialNumber: "BMC-IP-SN-4",
				BmcIpAddress:        &originalBmcIP,
				BmcIpAllocation:     cutil.GetPtr(cdbm.ExpectedMachineBmcIPAllocationFixed),
				Name:                &preservedName,
				CreatedBy:           ipu.ID,
			})
			require.NoError(t, err)

			sku := cwu.TestBuildSku(t, dbSession, uuid.NewString(), st)
			_, err = dbSession.DB.ExecContext(ctx, `CREATE FUNCTION fail_expected_machine_sku_update() RETURNS trigger LANGUAGE plpgsql AS $$
			BEGIN
				IF OLD.bmc_ip_address IS NOT NULL OR OLD.bmc_ip_allocation IS NOT NULL THEN
					RAISE EXCEPTION 'BMC address and policy were not cleared';
				END IF;
				RAISE EXCEPTION 'injected failure after BMC IP clear';
			END $$`)
			require.NoError(t, err)
			defer func() {
				_, cleanupErr := dbSession.DB.ExecContext(ctx, "DROP FUNCTION fail_expected_machine_sku_update() CASCADE")
				require.NoError(t, cleanupErr)
			}()
			_, err = dbSession.DB.ExecContext(ctx, fmt.Sprintf("CREATE TRIGGER fail_sku_update BEFORE UPDATE ON expected_machine FOR EACH ROW WHEN (OLD.id = '%s' AND NEW.sku_id IS DISTINCT FROM OLD.sku_id) EXECUTE FUNCTION fail_expected_machine_sku_update()", emID))
			require.NoError(t, err)
			var writes []error
			hook := &testExpectedMachineWriteHook{
				rowID: emID,
				afterWrite: func(event *bun.QueryEvent) {
					writes = append(writes, event.Err)
				},
			}
			dbSession.DB.AddQueryHook(hook)
			cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.ExpectedMachine)(nil))
			before, err := emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			err = mei.UpdateExpectedMachinesInDB(ctx, st.ID, &corev1.ExpectedMachineInventory{
				ExpectedMachines: []*corev1.ExpectedMachine{
					{
						Id:                  &corev1.UUID{Value: emID.String()},
						BmcMacAddress:       "00:11:22:33:66:04",
						ChassisSerialNumber: "BMC-IP-SN-4",
						BmcIpAddress:        nil,
						SkuId:               &sku.ID,
					},
				},
				Timestamp:       timestamppb.Now(),
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			})
			require.NoError(t, err, "per-record reconciliation errors remain best effort")
			require.Len(t, writes, 2)
			require.NoError(t, writes[0], "the BMC IP clear must execute before the failing update")
			require.ErrorContains(t, writes[1], "injected failure after BMC IP clear")

			unchanged, err := emDAO.Get(ctx, nil, emID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, before, unchanged, "the failed update must roll back the preceding BMC IP clear")
		})
	})

	t.Run("keep a recent machine missing from inventory", func(t *testing.T) {
		ctx := context.Background()

		dbSession := testExpectedMachineInitDB(t)
		defer dbSession.Close()

		testExpectedMachineSetupSchema(t, dbSession)

		ipOrg := "test-provider-org"
		ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

		ipu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
		ip := cwu.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)
		st := cwu.TestBuildSite(t, dbSession, ip, "test-site-race", cdbm.SiteStatusRegistered, nil, ipu)

		// Create an ExpectedMachine: newly create record will have a timestamp within race condition window
		emDAO := cdbm.NewExpectedMachineDAO(dbSession)
		recentEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              st.ID,
			BmcMacAddress:       "00:11:22:33:44:AA",
			ChassisSerialNumber: "SN-RECENT",
			CreatedBy:           ipu.ID,
		})
		assert.NoError(t, err)

		tSiteClientPool := testTemporalSiteClientPool(t)

		mei := ManageExpectedMachine{
			dbSession:      dbSession,
			siteClientPool: tSiteClientPool,
		}

		// Send inventory without this machine - it should NOT be deleted due to race condition
		inventory := &corev1.ExpectedMachineInventory{
			ExpectedMachines: []*corev1.ExpectedMachine{},
			Timestamp:        timestamppb.Now(),
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		}

		err = mei.UpdateExpectedMachinesInDB(ctx, st.ID, inventory)
		assert.NoError(t, err)

		// Verify the machine was NOT deleted
		filterInput := cdbm.ExpectedMachineFilterInput{SiteIDs: []uuid.UUID{st.ID}}
		allMachines, _, gerr := emDAO.GetAll(ctx, nil, filterInput, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		assert.NoError(t, gerr)

		// Check if the recent machine still exists
		found := false
		for _, em := range allMachines {
			if em.ID == recentEM.ID {
				found = true
				break
			}
		}
		assert.True(t, found, "Recently updated ExpectedMachine should NOT be deleted due to race condition")
	})
}

func TestNewManageExpectedMachine(t *testing.T) {
	type args struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
	}

	dbSession := &cdb.Session{}
	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)
	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)
	scp := sc.NewClientPool(tcfg)

	tests := []struct {
		name string
		args args
		want ManageExpectedMachine
	}{
		{
			name: "test new ManageExpectedMachine instantiation",
			args: args{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
			want: ManageExpectedMachine{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := NewManageExpectedMachine(tt.args.dbSession, tt.args.siteClientPool)
			assert.Equal(t, tt.want.dbSession, got.dbSession, "dbSession should match")
			assert.Equal(t, tt.want.siteClientPool, got.siteClientPool, "siteClientPool should match")
			assert.Equal(t, pendingBatchHistoryBudget, got.historyObservationBudget, "history observation must retain its aggregate bound")
			assert.Equal(t, pendingBatchRecoveryBudget, got.recoveryBudget, "recovery must retain its activity-wide bound")
		})
	}
}
