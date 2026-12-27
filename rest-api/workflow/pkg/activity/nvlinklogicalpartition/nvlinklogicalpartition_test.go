// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package nvlinklogicalpartition

import (
	"context"
	"fmt"
	"os"
	"testing"
	"time"

	"go.temporal.io/sdk/testsuite"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun/extra/bundebug"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	cwu "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"

	tmocks "go.temporal.io/sdk/mocks"

	cwutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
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

func testNVLinkLogicalPartitionInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))
	return dbSession
}

func testNVLinkLogicalPartitionSetupSchema(t *testing.T, dbSession *cdb.Session) {
	// create Infrastructure Provider table
	err := dbSession.DB.ResetModel(context.Background(), (*cdbm.InfrastructureProvider)(nil))
	assert.Nil(t, err)
	// create Site table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Site)(nil))
	assert.Nil(t, err)
	// create Tenant table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Tenant)(nil))
	require.NoError(t, err)
	// create TenantSite table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.TenantSite)(nil))
	assert.Nil(t, err)
	// create Status Details table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.StatusDetail)(nil))
	assert.Nil(t, err)
	// create NVLinkLogicalPartition table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.NVLinkLogicalPartition)(nil))
	assert.Nil(t, err)
	// create User table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.User)(nil))
	assert.Nil(t, err)
}

func TestManageNVLinkLogicalPartition_UpdateNVLinkLogicalPartitionsInDB(t *testing.T) {
	ctx := context.Background()
	dbSession := testNVLinkLogicalPartitionInitDB(t)
	defer dbSession.Close()

	testNVLinkLogicalPartitionSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := cwu.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := cwu.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := cwu.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := cwu.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	st2 := cwu.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	st3 := cwu.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	st4 := cwu.TestBuildSite(t, dbSession, ip, "test-site-4", cdbm.SiteStatusRegistered, nil, ipu)
	st5 := cwu.TestBuildSite(t, dbSession, ip, "test-site-5", cdbm.SiteStatusRegistered, nil, ipu)
	st6 := cwu.TestBuildSite(t, dbSession, ip, "test-site-6", cdbm.SiteStatusRegistered, nil, ipu)
	st7 := cwu.TestBuildSite(t, dbSession, ip, "test-site-7", cdbm.SiteStatusRegistered, nil, ipu)
	// No TenantSite association, so the Tenant has no access to this Site.
	st8 := cwu.TestBuildSite(t, dbSession, ip, "test-site-8", cdbm.SiteStatusRegistered, nil, ipu)

	ts1 := cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st1.ID, tn.ID)
	assert.NotNil(t, ts1)
	cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st3.ID, tnu.ID)
	cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st4.ID, tnu.ID)
	cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st5.ID, tnu.ID)
	cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st6.ID, tnu.ID)
	cwu.TestBuildTenantSiteAssociation(t, dbSession, tnOrg, tn.ID, st7.ID, tnu.ID)

	nvllp1 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-1", cwutil.GetPtr("Test description"), st1, tn, cdbm.NVLinkLogicalPartitionStatusPending, false)
	assert.NotNil(t, nvllp1)

	// Set updated earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err := dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp1.ID.String())
	assert.NoError(t, err)

	nvllp2 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-2", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusProvisioning, false)
	assert.NotNil(t, nvllp2)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp2.ID.String())
	assert.NoError(t, err)

	nvllp3 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-3", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusDeleting, false)
	assert.NotNil(t, nvllp3)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp3.ID.String())
	assert.NoError(t, err)

	nvllp4 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-4", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusDeleting, false)
	assert.NotNil(t, nvllp4)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp4.ID.String())
	assert.NoError(t, err)

	nvllp5 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-5", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusDeleting, false)
	assert.NotNil(t, nvllp5)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp5.ID.String())
	assert.NoError(t, err)

	nvllp6 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-6", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusDeleting, false)
	assert.NotNil(t, nvllp6)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp6.ID.String())
	assert.NoError(t, err)

	nvllp7 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-7", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusReady, false)
	assert.NotNil(t, nvllp7)

	// Set created and updated earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET created = ?, updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp7.ID.String())
	assert.NoError(t, err)

	nvllp8 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-8", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusError, true)
	assert.NotNil(t, nvllp8)

	nvllp9 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-9", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusProvisioning, false)
	assert.NotNil(t, nvllp9)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp9.ID.String())
	assert.NoError(t, err)

	nvllp10 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-10", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusDeleting, false)
	assert.NotNil(t, nvllp10)

	// Set created earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp10.ID.String())
	assert.NoError(t, err)

	nvllp11 := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp-11", nil, st1, tn, cdbm.NVLinkLogicalPartitionStatusReady, false)
	assert.NotNil(t, nvllp11)

	// Set created and updated earlier than the inventory receipt interval (with buffer to exceed threshold)
	_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET created = ?, updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*2), nvllp11.ID.String())
	assert.NoError(t, err)

	recoveredNvllpID := uuid.New()
	failedRecoveredNvllpID := uuid.New()
	terminalNvllpID := uuid.New()
	noSiteAccessNvllpID := uuid.New()
	recoveredDescription := "recovered from Site inventory"

	// Names are unique per Tenant, so this conflicts with the Site-only Partition on st3.
	cwu.TestBuildNVLinkLogicalPartition(
		t,
		dbSession,
		"site-only-nvllp",
		nil,
		st7,
		tn,
		cdbm.NVLinkLogicalPartitionStatusReady,
		false,
	)

	softDeletedNvllp := cwu.TestBuildNVLinkLogicalPartition(
		t,
		dbSession,
		"test-nvllp-soft-deleted",
		cwutil.GetPtr("old description"),
		st4,
		tn,
		cdbm.NVLinkLogicalPartitionStatusDeleting,
		true,
	)
	nvllpDAO := cdbm.NewNVLinkLogicalPartitionDAO(dbSession)
	softDeletedLabels := cdbm.Labels{"owner": "tenant"}
	_, err = nvllpDAO.Update(ctx, nil, cdbm.NVLinkLogicalPartitionUpdateInput{NVLinkLogicalPartitionID: softDeletedNvllp.ID, Labels: softDeletedLabels})
	require.NoError(t, err)
	err = nvllpDAO.Delete(ctx, nil, softDeletedNvllp.ID)
	require.NoError(t, err)
	cwu.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.NVLinkLogicalPartition)(nil), softDeletedNvllp.ID)

	// Build NVLink Logical Partition inventory that is paginated
	// Generate data for 34 NVLinkLogicalPartitions reported from Site Agent while Cloud has 38 NVLinkLogicalPartitions
	pagedIbps := []*cdbm.NVLinkLogicalPartition{}
	pagedInvIds := []string{}
	for i := 0; i < 38; i++ {
		nvllp := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, fmt.Sprintf("test-vpc-paged-%d", i), nil, st2, tn, cdbm.NVLinkLogicalPartitionStatusReady, false)
		// Update created and updated timestamps to be earlier than inventory processing interval (with buffer to exceed threshold)
		_, err = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET created = ?, updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*3), time.Now().Add(-time.Duration(cwutil.DefaultInventoryReceiptInterval)*3), nvllp.ID.String())
		assert.NoError(t, err)
		pagedIbps = append(pagedIbps, nvllp)
		pagedInvIds = append(pagedInvIds, nvllp.ID.String())
	}

	pagedCtrlNvllps := []*corev1.NVLinkLogicalPartition{}
	for i := 0; i < 34; i++ {
		ctrlNvllp := &corev1.NVLinkLogicalPartition{
			Id: &corev1.NVLinkLogicalPartitionId{Value: pagedIbps[i].ID.String()},
			Config: &corev1.NVLinkLogicalPartitionConfig{
				Metadata: &corev1.Metadata{
					Name: pagedIbps[i].ID.String(),
				},
			},
		}
		pagedCtrlNvllps = append(pagedCtrlNvllps, ctrlNvllp)
	}

	siteOnlyInventory := &corev1.NVLinkLogicalPartitionInventory{
		Partitions: []*corev1.NVLinkLogicalPartition{
			{
				Id: &corev1.NVLinkLogicalPartitionId{Value: recoveredNvllpID.String()},
				Config: &corev1.NVLinkLogicalPartitionConfig{
					Metadata: &corev1.Metadata{
						Name:        "site-only-nvllp",
						Description: recoveredDescription,
						Labels:      []*corev1.Label{{Key: "workload", Value: cwutil.GetPtr("training")}},
					},
					TenantOrganizationId: tn.Org,
				},
				Status: &corev1.NVLinkLogicalPartitionStatus{
					State: corev1.TenantState_READY,
				},
			},
		},
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
	}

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
		ctx                             context.Context
		siteID                          uuid.UUID
		nvLinkLogicalPartitionInventory *corev1.NVLinkLogicalPartitionInventory
	}

	tests := []struct {
		name                            string
		fields                          fields
		args                            args
		updatedNVLinkLogicalPartitions  []*cdbm.NVLinkLogicalPartition
		readyNVLinkLogicalPartitions    []*cdbm.NVLinkLogicalPartition
		deletedNVLinkLogicalPartitions  []*cdbm.NVLinkLogicalPartition
		missingNVLinkLogicalPartitions  []*cdbm.NVLinkLogicalPartition
		deletingNVLinkLogicalPartitions []*cdbm.NVLinkLogicalPartition
		restoredNVLinkLogicalPartition  *cdbm.NVLinkLogicalPartition

		wantErr bool
		check   func(t *testing.T)
	}{
		{
			name: "test NVLinkLogicalPartition inventory processing error, non-existent Site",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: uuid.New(),
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{},
				},
			},
			wantErr: true,
		},
		{
			name: "test NVLinkLogicalPartition inventory processing success",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st1.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: nvllp1.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name:        nvllp1.ID.String(),
									Description: "Test description updated",
								},
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_PROVISIONING,
							},
						},
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: nvllp2.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name: nvllp2.ID.String(),
								},
							},
						},
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: nvllp3.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name:        nvllp3.ID.String(),
									Description: "Test description updated",
								},
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_PROVISIONING,
							},
						},
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: nvllp8.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name: nvllp8.ID.String(),
								},
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: uuid.NewString()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name: nvllp9.ID.String(),
								},
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: uuid.NewString()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata: &corev1.Metadata{
									Name: nvllp10.ID.String(),
								},
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
					},
				},
			},
			updatedNVLinkLogicalPartitions:  []*cdbm.NVLinkLogicalPartition{nvllp1},
			deletedNVLinkLogicalPartitions:  []*cdbm.NVLinkLogicalPartition{nvllp5, nvllp6},
			missingNVLinkLogicalPartitions:  []*cdbm.NVLinkLogicalPartition{nvllp7, nvllp11},
			deletingNVLinkLogicalPartitions: []*cdbm.NVLinkLogicalPartition{nvllp3},
			restoredNVLinkLogicalPartition:  nvllp8,
			wantErr:                         false,
		},
		{
			name: "test NVLink Logical Partition inventory auto-creates partition found only on Site",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:                             ctx,
				siteID:                          st3.ID,
				nvLinkLogicalPartitionInventory: siteOnlyInventory,
			},
			check: func(t *testing.T) {
				t.Helper()

				recovered, rerr := cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, recoveredNvllpID, nil)
				require.NoError(t, rerr)
				require.NotNil(t, recovered)
				assert.Equal(t, recoveredNvllpID, recovered.ID)
				assert.Equal(t, "site-only-nvllp-recovered-"+recoveredNvllpID.String()[:8], recovered.Name)
				require.NotNil(t, recovered.Description)
				assert.Equal(t, recoveredDescription, *recovered.Description)
				assert.Equal(t, cdbm.Labels{"workload": "training"}, recovered.Labels)
				assert.Equal(t, tn.Org, recovered.Org)
				assert.Equal(t, st3.ID, recovered.SiteID)
				assert.Equal(t, tn.ID, recovered.TenantID)
				assert.Equal(t, tn.CreatedBy, recovered.CreatedBy)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusReady, recovered.Status)
				assert.False(t, recovered.IsMissingOnSite)

				statusDetails, total, rerr := cdbm.NewStatusDetailDAO(dbSession).GetAll(
					ctx,
					nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{recovered.ID.String()}},
					cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
				)
				require.NoError(t, rerr)
				assert.Equal(t, 1, total)
				if assert.Len(t, statusDetails, 1) {
					assert.Equal(t, string(cdbm.NVLinkLogicalPartitionStatusReady), statusDetails[0].Status)
					assert.Equal(t, cwutil.GetPtr("NVLink Logical Partition was found on Site, ready for use"), statusDetails[0].Message)
				}

				// Once the row is past the stale-inventory window, the Site name must still not
				// replace the recovered name.
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.NVLinkLogicalPartition)(nil))
				err := NewManageNVLinkLogicalPartition(dbSession, tSiteClientPool).UpdateNVLinkLogicalPartitionsInDB(ctx, st3.ID, siteOnlyInventory)
				require.NoError(t, err)

				recovered, rerr = cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, recoveredNvllpID, nil)
				require.NoError(t, rerr)
				assert.Equal(t, "site-only-nvllp-recovered-"+recoveredNvllpID.String()[:8], recovered.Name)
			},
		},
		{
			name: "test NVLink Logical Partition inventory recovers failed partition with error history",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st6.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: failedRecoveredNvllpID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata:             &corev1.Metadata{Name: "failed-site-only-nvllp"},
								TenantOrganizationId: tn.Org,
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_FAILED,
							},
						},
					},
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				},
			},
			check: func(t *testing.T) {
				t.Helper()

				recovered, rerr := cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, failedRecoveredNvllpID, nil)
				require.NoError(t, rerr)
				require.NotNil(t, recovered)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusError, recovered.Status)

				statusDetails, total, rerr := cdbm.NewStatusDetailDAO(dbSession).GetAll(
					ctx,
					nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{recovered.ID.String()}},
					cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
				)
				require.NoError(t, rerr)
				assert.Equal(t, 1, total)
				if assert.Len(t, statusDetails, 1) {
					assert.Equal(t, string(cdbm.NVLinkLogicalPartitionStatusError), statusDetails[0].Status)
					assert.Equal(t, cwutil.GetPtr("NVLink Logical Partition was found on Site"), statusDetails[0].Message)
				}
			},
		},
		{
			name: "test NVLink Logical Partition inventory restores soft-deleted partition",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st4.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: softDeletedNvllp.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata:             &corev1.Metadata{Name: softDeletedNvllp.ID.String()},
								TenantOrganizationId: tn.Org,
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
					},
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				},
			},
			check: func(t *testing.T) {
				t.Helper()

				restored, rerr := cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, softDeletedNvllp.ID, nil)
				require.NoError(t, rerr)
				require.NotNil(t, restored)
				assert.Nil(t, restored.Deleted)
				assert.Equal(t, softDeletedNvllp.Name, restored.Name)
				assert.Nil(t, restored.Description)
				// The Site reports no labels, as an older Core does.
				assert.Equal(t, softDeletedLabels, restored.Labels)

				// A later inventory cycle past the stale-inventory window still reports the ID as
				// the name, which must not replace the restored name.
				cwu.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.NVLinkLogicalPartition)(nil))
				err := NewManageNVLinkLogicalPartition(dbSession, tSiteClientPool).UpdateNVLinkLogicalPartitionsInDB(ctx, st4.ID, &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: softDeletedNvllp.ID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata:             &corev1.Metadata{Name: softDeletedNvllp.ID.String()},
								TenantOrganizationId: tn.Org,
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
					},
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				})
				require.NoError(t, err)

				restored, rerr = cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, softDeletedNvllp.ID, nil)
				require.NoError(t, rerr)
				assert.Equal(t, softDeletedNvllp.Name, restored.Name)
				assert.False(t, restored.IsMissingOnSite)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusReady, restored.Status)

				statusDetails, total, rerr := cdbm.NewStatusDetailDAO(dbSession).GetAll(
					ctx,
					nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{restored.ID.String()}},
					cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
				)
				require.NoError(t, rerr)
				assert.Equal(t, 1, total)
				if assert.Len(t, statusDetails, 1) {
					assert.Equal(t, string(cdbm.NVLinkLogicalPartitionStatusReady), statusDetails[0].Status)
					assert.Equal(t, cwutil.GetPtr("NVLink Logical Partition was found on Site, ready for use"), statusDetails[0].Message)
				}
			},
		},
		{
			name: "test NVLink Logical Partition inventory recovers partition for Tenant without Site access",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st8.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: noSiteAccessNvllpID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata:             &corev1.Metadata{Name: "no-site-access-nvllp"},
								TenantOrganizationId: tn.Org,
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_READY,
							},
						},
					},
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				},
			},
			check: func(t *testing.T) {
				t.Helper()

				recovered, rerr := cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, noSiteAccessNvllpID, nil)
				require.NoError(t, rerr)
				assert.Equal(t, tn.ID, recovered.TenantID)
				assert.Equal(t, st8.ID, recovered.SiteID)
				assert.Equal(t, "no-site-access-nvllp", recovered.Name)
			},
		},
		{
			name: "test NVLink Logical Partition inventory skips terminal Site-only partition",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st5.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: []*corev1.NVLinkLogicalPartition{
						{
							Id: &corev1.NVLinkLogicalPartitionId{Value: terminalNvllpID.String()},
							Config: &corev1.NVLinkLogicalPartitionConfig{
								Metadata:             &corev1.Metadata{Name: "terminating-site-only-nvllp"},
								TenantOrganizationId: tn.Org,
							},
							Status: &corev1.NVLinkLogicalPartitionStatus{
								State: corev1.TenantState_TERMINATING,
							},
						},
					},
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				},
			},
			check: func(t *testing.T) {
				t.Helper()

				_, rerr := cdbm.NewNVLinkLogicalPartitionDAO(dbSession).GetByID(ctx, nil, terminalNvllpID, nil)
				assert.Equal(t, cdb.ErrDoesNotExist, rerr)
			},
		},
		{
			name: "test paged NVLinkLogicalPartition inventory processing, empty inventory",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st1.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions:      []*corev1.NVLinkLogicalPartition{},
					Timestamp:       timestamppb.Now(),
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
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
			name: "test paged NVLinkLogicalPartition inventory processing, first page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: pagedCtrlNvllps[0:10],
					Timestamp:  timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			readyNVLinkLogicalPartitions: pagedIbps[0:34],
		},
		{
			name: "test paged NVLinkLogicalPartition inventory processing, last page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				nvLinkLogicalPartitionInventory: &corev1.NVLinkLogicalPartitionInventory{
					Partitions: pagedCtrlNvllps[30:34],
					Timestamp:  timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 4,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			readyNVLinkLogicalPartitions:   pagedIbps[0:34],
			missingNVLinkLogicalPartitions: pagedIbps[34:38],
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mnvllp := ManageNVLinkLogicalPartition{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			// Mock the "UpdateNVLinkLogicalPartitionsInDB" activity
			mtc := &tmocks.Client{}
			mnvllp.siteClientPool.IDClientMap[st1.ID.String()] = mtc

			cwu.TestInventoryAgeUpdatedTimestamp(tt.args.ctx, t, dbSession, (*cdbm.NVLinkLogicalPartition)(nil))

			err := mnvllp.UpdateNVLinkLogicalPartitionsInDB(tt.args.ctx, tt.args.siteID, tt.args.nvLinkLogicalPartitionInventory)
			assert.Equal(t, tt.wantErr, err != nil)

			if tt.wantErr {
				return
			}

			nvllpDAO := cdbm.NewNVLinkLogicalPartitionDAO(dbSession)
			// Check that NVLinkLogicalPartition status was updated in DB for NVLinkLogicalPartition1
			for _, nvllp := range tt.updatedNVLinkLogicalPartitions {
				unvllp, _ := nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusProvisioning, unvllp.Status)
				assert.Equal(t, tt.args.nvLinkLogicalPartitionInventory.Partitions[0].Config.Metadata.Description, *unvllp.Description)
			}

			for _, nvllp := range tt.readyNVLinkLogicalPartitions {
				unvllp, _ := nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)

				assert.False(t, unvllp.IsMissingOnSite)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusReady, unvllp.Status)
			}

			for _, nvllp := range tt.deletedNVLinkLogicalPartitions {
				_, err = nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)
				require.Equal(t, cdb.ErrDoesNotExist, err, fmt.Sprintf("NVLink Logical Partition %s should have been deleted", nvllp.Name))
			}

			for _, nvllp := range tt.missingNVLinkLogicalPartitions {
				uv, _ := nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)
				assert.True(t, uv.IsMissingOnSite)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusError, uv.Status)
			}

			for _, nvllp := range tt.deletingNVLinkLogicalPartitions {
				uv, _ := nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusDeleting, uv.Status, "Deleting status should not be overwritten by inventory")
			}

			if tt.restoredNVLinkLogicalPartition != nil {
				rv, _ := nvllpDAO.GetByID(ctx, nil, tt.restoredNVLinkLogicalPartition.ID, nil)
				assert.False(t, rv.IsMissingOnSite)
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusReady, rv.Status)
			}

			if tt.check != nil {
				tt.check(t)
			}
		})
	}

	t.Run("recent updates during deletion reconciliation", func(t *testing.T) {
		cases := []struct {
			name            string
			status          cdbm.NVLinkLogicalPartitionStatus
			inventoryFailed bool
			page            *corev1.InventoryPage
			reportPartition bool
			reportID        bool
			wantDeleted     bool
		}{
			{
				name:        "missing deleting partition is removed despite repeated updates",
				status:      cdbm.NVLinkLogicalPartitionStatusDeleting,
				wantDeleted: true,
			},
			{
				name:        "empty paged inventory removes deleting partition",
				status:      cdbm.NVLinkLogicalPartitionStatusDeleting,
				page:        &corev1.InventoryPage{CurrentPage: 1, TotalPages: 0, TotalItems: 0},
				wantDeleted: true,
			},
			{
				name:            "reported deleting partition is retained",
				status:          cdbm.NVLinkLogicalPartitionStatusDeleting,
				reportPartition: true,
			},
			{
				name:     "deleting partition reported on another page is retained",
				status:   cdbm.NVLinkLogicalPartitionStatusDeleting,
				page:     &corev1.InventoryPage{CurrentPage: 2, TotalPages: 2, TotalItems: 1},
				reportID: true,
			},
			{
				name:   "non-final page retains missing deleting partition",
				status: cdbm.NVLinkLogicalPartitionStatusDeleting,
				page:   &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, TotalItems: 1},
			},
			{
				name:            "failed inventory retains missing deleting partition",
				status:          cdbm.NVLinkLogicalPartitionStatusDeleting,
				inventoryFailed: true,
			},
			{
				name:   "recent active partition is not marked missing",
				status: cdbm.NVLinkLogicalPartitionStatusReady,
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				site := cwu.TestBuildSite(t, dbSession, ip, uuid.NewString(), cdbm.SiteStatusRegistered, nil, ipu)
				nvllp := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, uuid.NewString(), nil, site, tn, tc.status, false)

				// Exercise the same DAO update used by repeated DELETE requests.
				for range 2 {
					var updateErr error
					nvllp, updateErr = nvllpDAO.Update(ctx, nil, cdbm.NVLinkLogicalPartitionUpdateInput{
						NVLinkLogicalPartitionID: nvllp.ID,
						Status:                   &tc.status,
					})
					require.NoError(t, updateErr)
				}
				require.True(t, site.IsTimeWithinStaleInventoryThreshold(nvllp.Updated))

				inventory := &corev1.NVLinkLogicalPartitionInventory{
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage:   tc.page,
				}
				if tc.inventoryFailed {
					inventory.InventoryStatus = corev1.InventoryStatus_INVENTORY_STATUS_FAILED
				}
				if tc.reportPartition {
					inventory.Partitions = []*corev1.NVLinkLogicalPartition{{
						Id:     &corev1.NVLinkLogicalPartitionId{Value: nvllp.ID.String()},
						Status: &corev1.NVLinkLogicalPartitionStatus{State: corev1.TenantState_TERMINATING},
					}}
				}
				if tc.reportID {
					inventory.InventoryPage.ItemIds = []string{nvllp.ID.String()}
				}

				manager := NewManageNVLinkLogicalPartition(dbSession, tSiteClientPool)
				updateErr := manager.UpdateNVLinkLogicalPartitionsInDB(ctx, site.ID, inventory)
				require.NoError(t, updateErr)

				stored, getErr := nvllpDAO.GetByID(ctx, nil, nvllp.ID, nil)
				if tc.wantDeleted {
					require.ErrorIs(t, getErr, cdb.ErrDoesNotExist)
					rows, _, listErr := nvllpDAO.GetAll(ctx, nil, cdbm.NVLinkLogicalPartitionFilterInput{
						NVLinkLogicalPartitionIDs: []uuid.UUID{nvllp.ID},
						IncludeDeleted:            true,
					}, cdbp.PageInput{}, nil)
					require.NoError(t, listErr)
					require.Len(t, rows, 1)
					assert.NotNil(t, rows[0].Deleted)

					return
				}

				require.NoError(t, getErr)
				assert.Nil(t, stored.Deleted)
				assert.Equal(t, tc.status, stored.Status)
				assert.False(t, stored.IsMissingOnSite)
				assert.True(t, stored.Updated.Equal(nvllp.Updated))
			})
		}
	})
	t.Run("inventory keeps REST labels", func(t *testing.T) {
		restLabels := cdbm.Labels{"owner": "tenant"}
		cases := []struct {
			name     string
			reported cdbm.Labels
		}{
			{name: "Site labels do not replace REST labels", reported: cdbm.Labels{"workload": "training"}},
			{name: "older Core reporting no labels does not clear REST labels"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				site := cwu.TestBuildSite(t, dbSession, ip, uuid.NewString(), cdbm.SiteStatusRegistered, nil, ipu)
				partition := cwu.TestBuildNVLinkLogicalPartition(t, dbSession, uuid.NewString(), nil, site, tn, cdbm.NVLinkLogicalPartitionStatusPending, false)
				_, updateErr := nvllpDAO.Update(ctx, nil, cdbm.NVLinkLogicalPartitionUpdateInput{NVLinkLogicalPartitionID: partition.ID, Labels: restLabels})
				require.NoError(t, updateErr)
				_, updateErr = dbSession.DB.Exec("UPDATE nvlink_logical_partition SET updated = ? WHERE id = ?", time.Now().Add(-2*time.Duration(cwutil.DefaultInventoryReceiptInterval)), partition.ID)
				require.NoError(t, updateErr)

				inventory := &corev1.NVLinkLogicalPartitionInventory{
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					Partitions: []*corev1.NVLinkLogicalPartition{{
						Id: &corev1.NVLinkLogicalPartitionId{Value: partition.ID.String()},
						Config: &corev1.NVLinkLogicalPartitionConfig{
							TenantOrganizationId: tnOrg,
							Metadata:             &corev1.Metadata{Name: partition.Name, Labels: tc.reported.ToProto()},
						},
						Status: &corev1.NVLinkLogicalPartitionStatus{State: corev1.TenantState_READY},
					}},
				}
				manager := NewManageNVLinkLogicalPartition(dbSession, tSiteClientPool)
				require.NoError(t, manager.UpdateNVLinkLogicalPartitionsInDB(ctx, site.ID, inventory))

				stored, getErr := nvllpDAO.GetByID(ctx, nil, partition.ID, nil)
				require.NoError(t, getErr)
				// Ready shows inventory wrote this row.
				assert.Equal(t, cdbm.NVLinkLogicalPartitionStatusReady, stored.Status)
				assert.Equal(t, restLabels, stored.Labels)
			})
		}
	})

}

func TestNewManageNVLinkLogicalPartition(t *testing.T) {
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
		want ManageNVLinkLogicalPartition
	}{
		{
			name: "test new ManageNVLinkLogicalPartition instantiation",
			args: args{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
			want: ManageNVLinkLogicalPartition{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := NewManageNVLinkLogicalPartition(tt.args.dbSession, tt.args.siteClientPool)
			assert.Equal(t, tt.want.dbSession, got.dbSession, "dbSession should match")
			assert.Equal(t, tt.want.siteClientPool, got.siteClientPool, "siteClientPool should match")
		})
	}
}
