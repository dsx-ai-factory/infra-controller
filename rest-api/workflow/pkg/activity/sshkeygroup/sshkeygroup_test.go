// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sshkeygroup

import (
	"context"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"golang.org/x/crypto/ssh"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	"os"

	"go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	tsdk "go.temporal.io/sdk/temporal"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"go.temporal.io/sdk/testsuite"
)

const (
	testRecoveredED25519Key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICip4hl6WjuVHs60PeikVUs0sWE/kPhk2D0rRHWsIuyL recovered@test"
	testRecoveredRSAKey     = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQCKAzJrQfiWS2z/fOfDkSromUi7wv9KYwtL4IROE8hBoF8KRPysSzIglcqE65+xjJP1utFFh3YXgpe+MQMeRTshVXyqqGo04nNAO+/XvgakAdPH2w6zC30Yd+Ex4AbeJkvV0NfVZdOad52W3LnDic5t1dyhcam4Ig8o97RH919Ih08RGcewKNF46WQODJr7SdA3o0/iPVHatkKmU2HNEx2gVbVMyttn4iuYmm12UeN7KESFEkHO5Ayu5hJS74mBwvytQH5iz63G7lVIa2bGPpK8/korRS/++gMl0oncFQYJ07FlInDhlT+BmotpMtWvHWI5Ajf+3rOfSSQ6w/whDh05"
)

func TestManageSSHKeyGroup_SyncSSHKeyGroupViaSiteAgent(t *testing.T) {

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		temporalsuit   testsuite.WorkflowTestSuite
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx                   context.Context
		siteID                uuid.UUID
		skgID                 uuid.UUID
		skgsaID               uuid.UUID
		requestedVersion      *string
		IsSSHKeyGroupDeleting *bool
		initialCreateErr      error
		createRequest         *corev1.CreateTenantKeysetRequest
		updateRequest         *corev1.UpdateTenantKeysetRequest
	}

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st1)

	st2 := util.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st2)

	// Keep the duplicate-create recovery on its own site so the inventory pass
	// below processes only the association written by that failed Sync call.
	st3 := util.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st3)

	// Likewise for the AlreadyExists recovery.
	st4 := util.TestBuildSite(t, dbSession, ip, "test-site-4", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st4)

	// Build SSHKeyGroup1
	skg1 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-1", tnOrg, cutil.GetPtr("test1"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg1)

	// Build SSHKeyGroupSiteAssociation1
	skgsa1 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg1.ID, st1.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa1)

	// Build SSH Keys
	sshKey1 := util.TestBuildSSHKey(t, dbSession, "test1", tn, "test1", tnu)
	assert.NotNil(t, sshKey1)

	sshKey2 := util.TestBuildSSHKey(t, dbSession, "test2", tn, "test2", tnu)
	assert.NotNil(t, sshKey2)

	// Build SSHKeyGroupAssociation1
	ska1 := util.TestBuildSSHKeyAssociation(t, dbSession, skg1.ID, sshKey1.ID, tnu.ID)
	assert.NotNil(t, ska1)

	ska2 := util.TestBuildSSHKeyAssociation(t, dbSession, skg1.ID, sshKey2.ID, tnu.ID)
	assert.NotNil(t, ska2)

	// Build SSHKeyGroup2
	skg2 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-2", tnOrg, cutil.GetPtr("test2"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg2)

	// Build SSHKeyGroupSiteAssociation1
	skgsa2 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg2.ID, st1.ID, cutil.GetPtr("1135"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa2)

	_ = util.TestBuildStatusDetail(t, dbSession, skgsa2.ID.String(), cdbm.SSHKeyGroupSiteAssociationStatusSynced, cutil.GetPtr(MsgSSHKeyGroupSynced))

	sshKey3 := util.TestBuildSSHKey(t, dbSession, "test3", tn, "test3", tnu)
	assert.NotNil(t, sshKey3)

	ska3 := util.TestBuildSSHKeyAssociation(t, dbSession, skg2.ID, sshKey3.ID, tnu.ID)
	assert.NotNil(t, ska3)

	ska4 := util.TestBuildSSHKeyAssociation(t, dbSession, skg2.ID, sshKey1.ID, tnu.ID)
	assert.NotNil(t, ska4)

	ska5 := util.TestBuildSSHKeyAssociation(t, dbSession, skg2.ID, sshKey2.ID, tnu.ID)
	assert.NotNil(t, ska5)

	// Build SSHKeyGroup3
	skg3 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-3", tnOrg, cutil.GetPtr("test3"), tn.ID, cutil.GetPtr("122746"), cdbm.SSHKeyGroupStatusDeleting, tnu.ID)
	assert.NotNil(t, skg3)

	// Build SSHKeyGroupSiteAssociation3
	skgsa3 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg3.ID, st2.ID, cutil.GetPtr("116735"), cdbm.SSHKeyGroupSiteAssociationStatusDeleting, tnu.ID)
	assert.NotNil(t, skgsa3)

	// Build SSHKeyGroup4
	skg4 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-4", tnOrg, cutil.GetPtr("test4"), tn.ID, cutil.GetPtr("112233"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg4)

	// Build SSHKeyGroup5
	skg5 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-5", tnOrg, cutil.GetPtr("test5"), tn.ID, cutil.GetPtr("112233"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg5)

	// Build  SSH key:group associations for SSHKeyGroup4
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg4.ID, sshKey3.ID, tnu.ID))
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg4.ID, sshKey1.ID, tnu.ID))
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg4.ID, sshKey2.ID, tnu.ID))

	// Build SSHKeyGroupSiteAssociation4 - Marked as missing on site.
	skgsa4 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg4.ID, st2.ID, cutil.GetPtr("445566"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa4)

	_ = util.TestBuildStatusDetail(t, dbSession, skgsa4.ID.String(), cdbm.SSHKeyGroupSiteAssociationStatusSynced, cutil.GetPtr(MsgSSHKeyGroupSynced))

	// Pretend something went wrong and the site reported a sshkeygroup list that didn't include skgsa4/SSHKeyGroupSiteAssociation4
	_, err := dbSession.DB.Exec("UPDATE ssh_key_group_site_association SET is_missing_on_site = ? WHERE id = ?", true, skgsa4.ID.String())
	assert.NoError(t, err)

	// Build SSHKeyGroupSiteAssociation5 - it is exists on site, but error mode in Cloud
	skgsa5 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg5.ID, st2.ID, cutil.GetPtr("445569"), cdbm.SSHKeyGroupSiteAssociationStatusError, tnu.ID)
	assert.NotNil(t, skgsa5)

	_ = util.TestBuildStatusDetail(t, dbSession, skgsa5.ID.String(), cdbm.SSHKeyGroupSiteAssociationStatusError, cutil.GetPtr("rpc error: code = Internal desc = Database Error: error returned from database: duplicate key value violates unique constraint \"tenant_keysets_pkey\" file=api/src/db/tenant.rs line=152 query=INSERT INTO tenant_keysets VALUES($1, $2, $3, $4) RETURNING *."))

	// Build SSHKeyGroup6 for duplicate key retry test
	skg6 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-6", tnOrg, cutil.GetPtr("test6"), tn.ID, cutil.GetPtr("122347"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg6)

	// Build SSHKeyGroupSiteAssociation6 - starts in Syncing, but has duplicate key error status detail
	// This simulates the state after first create attempt failed with duplicate key
	skgsa6 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg6.ID, st1.ID, cutil.GetPtr("1139"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa6)

	// Add status detail with duplicate key error - this makes IsSSHKeyGroupCreatedOnSite return true on retry
	// The error message contains ErrMsgSiteControllerDuplicateEntryFound so IsSSHKeyGroupCreatedOnSite returns true
	duplicateKeyErrorMsg := fmt.Sprintf("SSHKeyGroup already exists on Site: rpc error: code = Internal desc = Database Error: error returned from database: %s \"tenant_keysets_pkey\"", util.ErrMsgSiteControllerDuplicateEntryFound)
	_ = util.TestBuildStatusDetail(t, dbSession, skgsa6.ID.String(), cdbm.SSHKeyGroupSiteAssociationStatusError, cutil.GetPtr(duplicateKeyErrorMsg))

	// Build SSH Key associations for skg6
	ska6 := util.TestBuildSSHKeyAssociation(t, dbSession, skg6.ID, sshKey1.ID, tnu.ID)
	assert.NotNil(t, ska6)
	ska7 := util.TestBuildSSHKeyAssociation(t, dbSession, skg6.ID, sshKey2.ID, tnu.ID)
	assert.NotNil(t, ska7)

	// Build SSHKeyGroup7 for initial duplicate key failure test
	skg7 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-7", tnOrg, cutil.GetPtr("test7"), tn.ID, cutil.GetPtr("122348"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg7)

	// Build SSHKeyGroupSiteAssociation7 - starts in Syncing, no status detail (simulates first create attempt)
	skgsa7 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg7.ID, st3.ID, cutil.GetPtr("1140"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa7)

	// Build SSH Key associations for skg7
	ska8 := util.TestBuildSSHKeyAssociation(t, dbSession, skg7.ID, sshKey1.ID, tnu.ID)
	assert.NotNil(t, ska8)
	ska9 := util.TestBuildSSHKeyAssociation(t, dbSession, skg7.ID, sshKey2.ID, tnu.ID)
	assert.NotNil(t, ska9)

	// Build SSHKeyGroup8 for initial AlreadyExists failure test
	skg8 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-8", tnOrg, cutil.GetPtr("test8"), tn.ID, cutil.GetPtr("122349"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg8)

	// Build SSHKeyGroupSiteAssociation8 - starts in Syncing, no status detail (simulates first create attempt)
	skgsa8 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg8.ID, st4.ID, cutil.GetPtr("1141"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa8)
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg8.ID, sshKey1.ID, tnu.ID))

	// Build  SSH key:group associations for SSHKeyGroup4
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg5.ID, sshKey3.ID, tnu.ID))
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg5.ID, sshKey1.ID, tnu.ID))
	assert.NotNil(t, util.TestBuildSSHKeyAssociation(t, dbSession, skg5.ID, sshKey2.ID, tnu.ID))

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	tests := []struct {
		name    string
		fields  fields
		args    args
		want    error
		wantErr bool
	}{
		{
			name: "test SSHKeyGroup creation sync via site agent",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st1.ID,
				skgID:            skg1.ID,
				skgsaID:          skgsa1.ID,
				requestedVersion: skgsa1.Version,
				createRequest: &corev1.CreateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg1.ID.String(),
						OrganizationId: skg1.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa1.Version,
				},
			},
			want: nil,
		},
		{
			name: "test SSHKeyGroup update sync via site agent",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st1.ID,
				skgID:            skg2.ID,
				skgsaID:          skgsa2.ID,
				requestedVersion: skgsa2.Version,
				updateRequest: &corev1.UpdateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg2.ID.String(),
						OrganizationId: skg2.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey3.PublicKey,
								Comment:   sshKey3.Fingerprint,
							},
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa2.Version,
				},
			},
			want: nil,
		},
		{
			name: "test SSHKeyGroup sync in case of deleting via site agent, skip sync",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:                   context.Background(),
				siteID:                st2.ID,
				skgID:                 skg3.ID,
				skgsaID:               skgsa3.ID,
				requestedVersion:      skgsa3.Version,
				IsSSHKeyGroupDeleting: cutil.GetPtr(true),

				updateRequest: &corev1.UpdateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg3.ID.String(),
						OrganizationId: skg3.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey3.PublicKey,
								Comment:   sshKey3.Fingerprint,
							},
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa3.Version,
				},
			},
			want: nil,
		},
		{
			name: "test SSHKeyGroup sync in case of group missing on site when update requested",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st2.ID,
				skgID:            skg4.ID,
				skgsaID:          skgsa4.ID,
				requestedVersion: skgsa4.Version,
				createRequest: &corev1.CreateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg4.ID.String(),
						OrganizationId: skg4.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey3.PublicKey,
								Comment:   sshKey3.Fingerprint,
							},
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa4.Version,
				},
			},
			want: nil,
		},
		{
			name: "test SSHKeyGroup sync error due to non-existent SSH Key Group ID",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st1.ID,
				skgID:            uuid.New(),
				skgsaID:          uuid.New(),
				requestedVersion: cutil.GetPtr("1234"),
			},
			wantErr: true,
		},
		{
			name: "test SSHKeyGroup sync in case of group exists on site and error mode in cloud, update requested",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st2.ID,
				skgID:            skg5.ID,
				skgsaID:          skgsa5.ID,
				requestedVersion: skgsa5.Version,
				updateRequest: &corev1.UpdateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg5.ID.String(),
						OrganizationId: skg5.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey3.PublicKey,
								Comment:   sshKey3.Fingerprint,
							},
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa5.Version,
				},
			},
			want: nil,
		},
		{
			name: "test SSHKeyGroup create fails with duplicate key, retry calls update and succeeds",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st1.ID,
				skgID:            skg6.ID,
				skgsaID:          skgsa6.ID,
				requestedVersion: skgsa6.Version,
				// This test simulates the retry scenario after duplicate key error
				// The skgsa has an Error status detail with duplicate key message,
				// so IsSSHKeyGroupCreatedOnSite returns true, triggering update path
				updateRequest: &corev1.UpdateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg6.ID.String(),
						OrganizationId: skg6.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa6.Version,
				},
			},
			want: nil,
		},
		{
			name: "test sanitized duplicate error retries update when site version differs",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st3.ID,
				skgID:            skg7.ID,
				skgsaID:          skgsa7.ID,
				requestedVersion: skgsa7.Version,
				// This test simulates the initial create attempt that fails with duplicate key
				// on a Core that reports it as Internal rather than AlreadyExists
				initialCreateErr: status.Error(codes.Internal, "internal database error: duplicate key value violates unique constraint"),
				createRequest: &corev1.CreateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg7.ID.String(),
						OrganizationId: skg7.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
							{
								PublicKey: sshKey2.PublicKey,
								Comment:   sshKey2.Fingerprint,
							},
						},
					},
					Version: *skgsa7.Version,
				},
			},
			wantErr: true, // Expect error to be returned for duplicate key
		},
		{
			name: "test SSHKeyGroup create fails with AlreadyExists on initial attempt",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:              context.Background(),
				siteID:           st4.ID,
				skgID:            skg8.ID,
				skgsaID:          skgsa8.ID,
				requestedVersion: skgsa8.Version,
				initialCreateErr: fmt.Errorf("workflow execution error: %w", tsdk.NewNonRetryableApplicationError(
					"rpc error: code = AlreadyExists desc = keyset already exists", swe.ErrTypeNICoAlreadyExists, nil)),
				createRequest: &corev1.CreateTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skg8.ID.String(),
						OrganizationId: skg8.Org,
					},
					KeysetContent: &corev1.TenantKeysetContent{
						PublicKeys: []*corev1.TenantPublicKey{
							{
								PublicKey: sshKey1.PublicKey,
								Comment:   sshKey1.Fingerprint,
							},
						},
					},
					Version: *skgsa8.Version,
				},
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageSSHKeyGroup{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			mtc := &tmocks.Client{}
			mv.siteClientPool.IDClientMap[tt.args.siteID.String()] = mtc

			testWorkflowID := "test-workflowid"
			testRunID := "test-runid"

			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return(testWorkflowID)
			mockWorkflowRun.On("GetRunID").Return(testRunID)

			// Handle duplicate key error case for initial create failure
			if tt.args.initialCreateErr != nil {
				mockWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(tt.args.initialCreateErr).Once()
				mtc.On("ExecuteWorkflow", mock.Anything, mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
					return opts.ID == "site-ssh-key-group-create-"+tt.args.skgID.String()+"-"+*tt.args.requestedVersion
				}), "CreateSSHKeyGroupV2", tt.args.createRequest).Return(mockWorkflowRun, nil).Once()
			} else {
				// Both create and update workflows now wait for completion synchronously
				mockWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(nil).Once()
				mockWorkflowRun.On("GetWithOptions", mock.Anything, mock.Anything).Return(nil).Once()

				if tt.args.createRequest != nil {
					mtc.On("ExecuteWorkflow", mock.Anything, mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
						return opts.ID == "site-ssh-key-group-create-"+tt.args.skgID.String()+"-"+*tt.args.requestedVersion
					}), "CreateSSHKeyGroupV2", tt.args.createRequest).Return(mockWorkflowRun, nil).Once()
				}

				if tt.args.updateRequest != nil {
					mtc.On("ExecuteWorkflow", mock.Anything, mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
						return opts.ID == "site-ssh-key-group-update-"+tt.args.skgID.String()+"-"+*tt.args.requestedVersion
					}), "UpdateSSHKeyGroupV2", tt.args.updateRequest).Return(mockWorkflowRun, nil).Once()
				}
			}

			err := mv.SyncSSHKeyGroupViaSiteAgent(tt.args.ctx, tt.args.siteID, tt.args.skgID, *tt.args.requestedVersion)
			assert.Equal(t, tt.wantErr, err != nil)

			// Verify duplicate key error handling
			if tt.args.initialCreateErr != nil {
				require.Error(t, err)
				assert.Contains(t, err.Error(), "duplicate key constraint")
				assert.Contains(t, err.Error(), "workflow will retry")

				// Verify that error status detail was created
				skgsaDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
				tvskgsa, err := skgsaDAO.GetByID(context.Background(), nil, tt.args.skgsaID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusError, tvskgsa.Status)

				statusDetailDAO := cdbm.NewStatusDetailDAO(mv.dbSession)
				tvskgsast, _, err := statusDetailDAO.GetAll(context.Background(), nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{tt.args.skgsaID.String()}}, cdbp.PageInput{})
				require.NoError(t, err)
				require.Len(t, tvskgsast, 1)
				require.NotNil(t, tvskgsast[0].Message)
				require.Equal(t, "SSH Key Group already exists on Site: "+util.ErrMsgSiteControllerDuplicateEntryFound, *tvskgsast[0].Message)
				require.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusError, tvskgsast[0].Status)

				retryWorkflowRun := &tmocks.WorkflowRun{}
				retryWorkflowRun.On("GetID").Return(testWorkflowID)
				retryWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(nil).Once()
				updateRequest := &corev1.UpdateTenantKeysetRequest{
					KeysetIdentifier: tt.args.createRequest.KeysetIdentifier,
					KeysetContent:    tt.args.createRequest.KeysetContent,
					Version:          *tt.args.requestedVersion,
				}
				mtc.On("ExecuteWorkflow", mock.Anything, mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
					return opts.ID == "site-ssh-key-group-update-"+tt.args.skgID.String()+"-"+*tt.args.requestedVersion
				}), "UpdateSSHKeyGroupV2", updateRequest).Return(retryWorkflowRun, nil).Once()

				// A mismatched inventory version must retry using the persisted duplicate
				// marker, rather than merely declaring the existing keyset synced.
				_, err = mv.UpdateSSHKeyGroupsInDB(tt.args.ctx, tt.args.siteID, &corev1.SSHKeyGroupInventory{
					TenantKeysets: []*corev1.TenantKeyset{{
						KeysetIdentifier: tt.args.createRequest.KeysetIdentifier,
						Version:          "older-site-version",
					}},
				})
				require.NoError(t, err)
				mtc.AssertExpectations(t)
				retryWorkflowRun.AssertExpectations(t)

				tvskgsa, err = skgsaDAO.GetByID(tt.args.ctx, nil, tt.args.skgsaID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, tvskgsa.Status)
				assert.Equal(t, *tt.args.requestedVersion, *tvskgsa.Version)
			}

			if !tt.wantErr {
				// Check if the SSHKeyGroup was updated in the DB
				skgsaDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
				tvskgsa, err := skgsaDAO.GetByID(context.Background(), nil, tt.args.skgsaID, nil)
				assert.Nil(t, err)

				if tt.args.IsSSHKeyGroupDeleting == nil {
					// For successful workflows (both create and update), status should be Synced
					assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, tvskgsa.Status)
				} else {
					assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusDeleting, tvskgsa.Status)
				}

				if tt.args.IsSSHKeyGroupDeleting == nil {
					statusDetailDAO := cdbm.NewStatusDetailDAO(mv.dbSession)
					tvskgsast, _, err := statusDetailDAO.GetAll(context.Background(), nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{tt.args.skgsaID.String()}}, cdbp.PageInput{})
					assert.Nil(t, err)
					assert.NotEqual(t, len(tvskgsast), 0)
					// For successful workflows (both create and update), message should be Synced
					assert.Equal(t, *tvskgsast[0].Message, MsgSSHKeyGroupSynced)
				}
			}
		})
	}
}

func TestManageSSHKeyGroup_UpdateSSHKeyGroupStatusInDB(t *testing.T) {
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st1)

	st2 := util.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st2)

	st3 := util.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st3)

	st4 := util.TestBuildSite(t, dbSession, ip, "test-site-4", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st4)

	st5 := util.TestBuildSite(t, dbSession, ip, "test-site-5", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st5)

	// Build SSHKeyGroup1
	skg1 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-1", tnOrg, cutil.GetPtr("test1"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skg1)

	// Build SSHKeyGroupSiteAssociation1
	skgsa1 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg1.ID, st1.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
	assert.NotNil(t, skgsa1)

	// Build SSHKeyGroup2
	skg2 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-2", tnOrg, cutil.GetPtr("test2"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg2)

	// Build SSHKeyGroupSiteAssociation2
	skgsa2 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg2.ID, st2.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusError, tnu.ID)
	assert.NotNil(t, skgsa2)

	// Build SSHKeyGroup3
	skg3 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-3", tnOrg, cutil.GetPtr("test3"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg3)

	// Build SSHKeyGroupSiteAssociation3
	skgsa3 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg3.ID, st3.ID, cutil.GetPtr("1135"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa3)

	// Build SSHKeyGroup4
	skg4 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-4", tnOrg, cutil.GetPtr("test4"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusDeleting, tnu.ID)
	assert.NotNil(t, skg4)

	// Build SSH Key for Group 4
	sshKey1 := util.TestBuildSSHKey(t, dbSession, "test1", tn, "test1", tnu)
	assert.NotNil(t, sshKey1)

	// Build SSHKeyAssociation for Group 4
	ska4 := util.TestBuildSSHKeyAssociation(t, dbSession, skg4.ID, sshKey1.ID, tnu.ID)
	assert.NotNil(t, ska4)

	// Build Instance components
	vpc := util.TestBuildVpc(t, dbSession, ip, st1, tn, "test-vpc")
	mc := util.TestBuildMachine(t, dbSession, ip.ID, st1.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	al := util.TestBuildAllocation(t, dbSession, ip, tn, st1, "test-allocation")
	it := util.TestBuildInstanceType(t, dbSession, ip, st1, "test-instance-type")
	_ = util.TestBuildAllocationContraints(t, dbSession, al, cdbm.AllocationResourceTypeInstanceType, it.ID, cdbm.AllocationConstraintTypeReserved, 5, ipu)
	os := util.TestBuildOperatingSystem(t, dbSession, "test-os")
	instance := util.TestBuildInstance(t, dbSession, "test-instance", tn.ID, ip.ID, st1.ID, it.ID, vpc.ID, &mc.ID, os.ID, cdbm.InstanceStatusReady)

	// Build SSHKeyGroupInstanceAssociation for Group 4
	skgia1 := util.TestBuildSSHKeyGroupInstanceAssociation(t, dbSession, skg1.ID, st1.ID, instance.ID, tnu.ID)
	assert.NotNil(t, skgia1)

	// Build SSHKeyGroup5
	skg5 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-5", tnOrg, cutil.GetPtr("test5"), tn.ID, cutil.GetPtr("122569"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg5)

	// Build SSHKeyGroupSiteAssociation5
	skgsa5 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg5.ID, st1.ID, cutil.GetPtr("113085"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa5)

	// Build SSHKeyGroup6
	skg6 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-6", tnOrg, cutil.GetPtr("test6"), tn.ID, cutil.GetPtr("12234578"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skg6)

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	type fields struct {
		dbSession      *cdb.Session
		env            *testsuite.TestWorkflowEnvironment
		siteClientPool *sc.ClientPool
	}

	type args struct {
		ctx                      context.Context
		skg                      *cdbm.SSHKeyGroup
		site                     *cdbm.Site
		expectSSHKeyGroupDelete  bool
		expectSSHKeyGroupError   bool
		expectSSHKeyGroupSynced  bool
		expectSSHKeyGroupSyncing bool
	}

	tests := []struct {
		name   string
		fields fields
		args   args
	}{
		{
			name: "test SSH Key Group status expect synced",
			fields: fields{
				dbSession:      dbSession,
				env:            env,
				siteClientPool: tSiteClientPool,
			},
			args: args{
				ctx:                     context.Background(),
				skg:                     skg1,
				expectSSHKeyGroupSynced: true,
				site:                    st1,
			},
		},
		{
			name: "test SSH Key Group status expect synced in case no association",
			fields: fields{
				dbSession:      dbSession,
				env:            env,
				siteClientPool: tSiteClientPool,
			},
			args: args{
				ctx:                     context.Background(),
				skg:                     skg6,
				expectSSHKeyGroupSynced: true,
				site:                    st1,
			},
		},
		{
			name: "test SSH Key Group status expect error",
			fields: fields{
				dbSession:      dbSession,
				env:            env,
				siteClientPool: tSiteClientPool,
			},
			args: args{
				ctx:                    context.Background(),
				skg:                    skg2,
				expectSSHKeyGroupError: true,
				site:                   st2,
			},
		},
		{
			name: "test SSH Key Group status expect syncing",
			fields: fields{
				dbSession:      dbSession,
				env:            env,
				siteClientPool: tSiteClientPool,
			},
			args: args{
				ctx:                      context.Background(),
				skg:                      skg3,
				expectSSHKeyGroupSyncing: true,
				site:                     st3,
			},
		},
		{
			name: "test SSH Key Group expect delete",
			fields: fields{
				dbSession:      dbSession,
				env:            env,
				siteClientPool: tSiteClientPool,
			},
			args: args{
				ctx:                     context.Background(),
				skg:                     skg4,
				expectSSHKeyGroupDelete: true,
				site:                    st4,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mskg := ManageSSHKeyGroup{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			mtc := &tmocks.Client{}
			mskg.siteClientPool.IDClientMap[tt.args.site.ID.String()] = mtc

			err := mskg.UpdateSSHKeyGroupStatusInDB(tt.args.ctx, tt.args.skg.ID.String())
			assert.NoError(t, err)

			skgDAO := cdbm.NewSSHKeyGroupDAO(dbSession)
			uskg, err := skgDAO.GetByID(context.Background(), nil, tt.args.skg.ID, nil)

			// Verify statuses
			if tt.args.expectSSHKeyGroupSynced {
				assert.Nil(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupStatusSynced, uskg.Status)
			}
			if tt.args.expectSSHKeyGroupDelete {
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
				assert.Nil(t, uskg)

				// Verify all SSHKeyAssociations are deleted
				skaDAO := cdbm.NewSSHKeyAssociationDAO(dbSession)
				_, skasCnt, err := skaDAO.GetAll(context.Background(), nil, cdbm.SSHKeyAssociationFilterInput{
					SSHKeyGroupIDs: []uuid.UUID{tt.args.skg.ID},
				}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 0, skasCnt)

				// Verify SSHKeyGroupInstanceAssociations are deleted
				skgiaDAO := cdbm.NewSSHKeyGroupInstanceAssociationDAO(dbSession)
				_, skgiasCnt, err := skgiaDAO.GetAll(context.Background(), nil, cdbm.SSHKeyGroupInstanceAssociationFilterInput{
					SSHKeyGroupIDs: []uuid.UUID{tt.args.skg.ID},
				}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 0, skgiasCnt)
			}
			if tt.args.expectSSHKeyGroupError {
				assert.Nil(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupStatusError, uskg.Status)
			}
			if tt.args.expectSSHKeyGroupSyncing {
				assert.Nil(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupStatusSyncing, uskg.Status)
			}
		})
	}
}

func TestManageSSHKeyGroup_createOrUpdateSSHKeyGroupFromSite(t *testing.T) {
	type fixture struct {
		dbSession    *cdb.Session
		provider     *cdbm.InfrastructureProvider
		providerUser *cdbm.User
		site         *cdbm.Site
		tenant       *cdbm.Tenant
		tenantUser   *cdbm.User
		allocation   *cdbm.Allocation
		manager      ManageSSHKeyGroup
	}
	type expectedState struct {
		groupID          uuid.UUID
		keyID            uuid.UUID
		keyAssocID       uuid.UUID
		siteAssocID      uuid.UUID
		otherSiteAssocID uuid.UUID
		wantRecovered    bool
		wantIdempotent   bool
	}

	setupFixture := func(t *testing.T) *fixture {
		dbSession := util.TestInitDB(t)
		t.Cleanup(func() {
			dbSession.Close()
		})
		util.TestSetupSchema(t, dbSession)

		providerOrg := "ssh-key-recovery-provider"
		providerUser := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{providerOrg}, []string{"FORGE_PROVIDER_ADMIN"})
		provider := util.TestBuildInfrastructureProvider(t, dbSession, "ssh-key-recovery-provider", providerOrg, providerUser)
		tenantOrg := "ssh-key-recovery-tenant"
		tenantUser := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tenantOrg}, []string{"FORGE_TENANT_ADMIN"})
		tenant := util.TestBuildTenant(t, dbSession, "SSH Key Recovery Tenant", tenantOrg, nil, tenantUser)
		site := util.TestBuildSite(t, dbSession, provider, "ssh-key-recovery-site", cdbm.SiteStatusRegistered, nil, providerUser)
		allocation := util.TestBuildAllocation(t, dbSession, provider, tenant, site, "ssh-key-recovery-allocation")

		return &fixture{
			dbSession:    dbSession,
			provider:     provider,
			providerUser: providerUser,
			site:         site,
			tenant:       tenant,
			tenantUser:   tenantUser,
			allocation:   allocation,
			manager:      ManageSSHKeyGroup{dbSession: dbSession},
		}
	}

	newReportedKeyset := func(groupID uuid.UUID, org string, publicKeys ...string) *corev1.TenantKeyset {
		keys := make([]*corev1.TenantPublicKey, 0, len(publicKeys))
		for _, publicKey := range publicKeys {
			keys = append(keys, &corev1.TenantPublicKey{PublicKey: publicKey})
		}
		return &corev1.TenantKeyset{
			KeysetIdentifier: &corev1.TenantKeysetIdentifier{
				OrganizationId: org,
				KeysetId:       groupID.String(),
			},
			KeysetContent: &corev1.TenantKeysetContent{PublicKeys: keys},
			Version:       "site-version",
		}
	}

	createGroup := func(t *testing.T, f *fixture, groupID uuid.UUID, tenant *cdbm.Tenant, user *cdbm.User) *cdbm.SSHKeyGroup {
		group, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).Create(context.Background(), nil, cdbm.SSHKeyGroupCreateInput{
			SSHKeyGroupID: &groupID,
			Name:          "existing-group",
			TenantOrg:     tenant.Org,
			TenantID:      tenant.ID,
			Version:       cutil.GetPtr("cloud-version"),
			Status:        cdbm.SSHKeyGroupStatusSynced,
			CreatedBy:     user.ID,
		})
		require.NoError(t, err)
		return group
	}

	createKey := func(t *testing.T, f *fixture, tenant *cdbm.Tenant, user *cdbm.User, publicKey string) *cdbm.SSHKey {
		parsedKey, _, _, _, err := ssh.ParseAuthorizedKey([]byte(publicKey))
		require.NoError(t, err)
		fingerprint := strings.TrimPrefix(ssh.FingerprintSHA256(parsedKey), "SHA256:")
		key, err := cdbm.NewSSHKeyDAO(f.dbSession).Create(context.Background(), nil, cdbm.SSHKeyCreateInput{
			Name:        "existing-key",
			TenantOrg:   tenant.Org,
			TenantID:    tenant.ID,
			PublicKey:   publicKey,
			Fingerprint: &fingerprint,
			CreatedBy:   user.ID,
		})
		require.NoError(t, err)
		return key
	}

	checkGroupNotCreated := func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
		_, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
	}

	tests := []struct {
		name           string
		publicKeys     []string
		mutateReported func(reported *corev1.TenantKeyset)
		prepare        func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState
		check          func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation)
	}{
		{
			name: "rejects missing keyset content",
			mutateReported: func(reported *corev1.TenantKeyset) {
				reported.KeysetContent = nil
			},
			check: checkGroupNotCreated,
		},
		{
			name: "rejects missing Tenant organization",
			mutateReported: func(reported *corev1.TenantKeyset) {
				reported.KeysetIdentifier.OrganizationId = ""
			},
			check: checkGroupNotCreated,
		},
		{
			name: "rejects non-UUID keyset ID",
			mutateReported: func(reported *corev1.TenantKeyset) {
				reported.KeysetIdentifier.KeysetId = "site-created-keyset"
			},
			check: checkGroupNotCreated,
		},
		{
			name: "rejects non-canonical UUID keyset ID",
			mutateReported: func(reported *corev1.TenantKeyset) {
				reported.KeysetIdentifier.KeysetId = strings.ToUpper(reported.KeysetIdentifier.KeysetId)
			},
			check: checkGroupNotCreated,
		},
		{
			name: "creates missing Group with an empty keyset",
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				return expectedState{groupID: groupID, wantRecovered: true}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				keys, count, err := cdbm.NewSSHKeyDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyFilterInput{SSHKeyGroupIDs: []uuid.UUID{expected.groupID}},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, err)
				assert.Zero(t, count)
				assert.Empty(t, keys)
			},
		},
		{
			name: "rejects nil public key",
			mutateReported: func(reported *corev1.TenantKeyset) {
				reported.KeysetContent.PublicKeys = []*corev1.TenantPublicKey{nil}
			},
			check: checkGroupNotCreated,
		},
		{
			name:       "rejects malformed public key",
			publicKeys: []string{"not-an-ssh-key"},
			check:      checkGroupNotCreated,
		},
		{
			name:       "rejects authorized key options",
			publicKeys: []string{`command="/bin/false" ` + testRecoveredED25519Key},
			check:      checkGroupNotCreated,
		},
		{
			name:       "rejects duplicate public key",
			publicKeys: []string{testRecoveredED25519Key, testRecoveredED25519Key},
			check:      checkGroupNotCreated,
		},
		{
			name:       "creates missing Group with keys and is idempotent",
			publicKeys: []string{testRecoveredED25519Key, testRecoveredRSAKey},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				return expectedState{groupID: groupID, wantRecovered: true, wantIdempotent: true}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				group, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupStatusSynced, group.Status)
				assert.Equal(t, reported.Version, *group.Version)
				assert.Contains(t, group.Name, "recovered-")

				keys, count, err := cdbm.NewSSHKeyDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyFilterInput{SSHKeyGroupIDs: []uuid.UUID{group.ID}},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, err)
				require.Equal(t, 2, count)
				require.Len(t, keys, 2)
				for _, key := range keys {
					assert.NotNil(t, key.Fingerprint)
					assert.Contains(t, key.Name, "recovered-key-")
				}

				associations, associationCount, err := cdbm.NewSSHKeyAssociationDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyAssociationFilterInput{SSHKeyGroupIDs: []uuid.UUID{group.ID}},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, err)
				assert.Equal(t, 2, associationCount)
				assert.Len(t, associations, 2)

				statusDetails, _, err := cdbm.NewStatusDetailDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{group.ID.String(), recovered.ID.String()}},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
				)
				require.NoError(t, err)
				assert.Len(t, statusDetails, 2)
			},
		},
		{
			name:       "restores stale deleted Group key and Site association",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				ctx := context.Background()
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				keyAssociation := util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				siteAssociation := util.TestBuildSSHKeyGroupSiteAssociation(
					t,
					f.dbSession,
					group.ID,
					f.site.ID,
					cutil.GetPtr("old-version"),
					cdbm.SSHKeyGroupSiteAssociationStatusSynced,
					f.tenantUser.ID,
				)

				require.NoError(t, cdbm.NewSSHKeyAssociationDAO(f.dbSession).Delete(ctx, nil, keyAssociation.ID))
				require.NoError(t, cdbm.NewSSHKeyGroupSiteAssociationDAO(f.dbSession).Delete(ctx, nil, siteAssociation.ID))
				require.NoError(t, cdbm.NewSSHKeyGroupDAO(f.dbSession).Delete(ctx, nil, group.ID))
				require.NoError(t, cdbm.NewSSHKeyDAO(f.dbSession).Delete(ctx, nil, key.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SSHKeyGroupSiteAssociation)(nil), siteAssociation.ID)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SSHKeyGroup)(nil), group.ID)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SSHKey)(nil), key.ID)

				return expectedState{
					groupID:       group.ID,
					keyID:         key.ID,
					keyAssocID:    keyAssociation.ID,
					siteAssocID:   siteAssociation.ID,
					wantRecovered: true,
				}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				assert.Equal(t, expected.siteAssocID, recovered.ID)
				group, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.SSHKeyGroupStatusSynced, group.Status)
				assert.Equal(t, "existing-group", group.Name)

				key, err := cdbm.NewSSHKeyDAO(f.dbSession).GetByID(context.Background(), nil, expected.keyID, nil)
				require.NoError(t, err)
				assert.Equal(t, "existing-key", key.Name)
				assert.Equal(t, testRecoveredED25519Key, key.PublicKey)

				associations, count, err := cdbm.NewSSHKeyAssociationDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyAssociationFilterInput{SSHKeyGroupIDs: []uuid.UUID{group.ID}},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, err)
				require.Equal(t, 1, count)
				assert.Equal(t, expected.keyID, associations[0].SSHKeyID)
			},
		},
		{
			name:       "defers recently deleted Group",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				require.NoError(t, cdbm.NewSSHKeyGroupDAO(f.dbSession).Delete(context.Background(), nil, group.ID))
				return expectedState{groupID: group.ID}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				_, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
			},
		},
		{
			name:       "rejects stale deleted Group when active REST keys differ",
			publicKeys: []string{testRecoveredRSAKey},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				ctx := context.Background()
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				require.NoError(t, cdbm.NewSSHKeyGroupDAO(f.dbSession).Delete(ctx, nil, group.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SSHKeyGroup)(nil), group.ID)
				return expectedState{groupID: group.ID}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				_, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
			},
		},
		{
			name:       "recovers association for matching active Group",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				keyAssociation := util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				otherSite := util.TestBuildSite(
					t,
					f.dbSession,
					f.provider,
					"ssh-key-recovery-other-site",
					cdbm.SiteStatusRegistered,
					nil,
					f.providerUser,
				)
				otherSiteAssociation := util.TestBuildSSHKeyGroupSiteAssociation(
					t,
					f.dbSession,
					group.ID,
					otherSite.ID,
					cutil.GetPtr("other-site-version"),
					cdbm.SSHKeyGroupSiteAssociationStatusSynced,
					f.tenantUser.ID,
				)
				return expectedState{
					groupID:          group.ID,
					keyID:            key.ID,
					keyAssocID:       keyAssociation.ID,
					otherSiteAssocID: otherSiteAssociation.ID,
					wantRecovered:    true,
				}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				assert.Equal(t, expected.groupID, recovered.SSHKeyGroupID)
				group, err := cdbm.NewSSHKeyGroupDAO(f.dbSession).GetByID(context.Background(), nil, expected.groupID, nil)
				require.NoError(t, err)
				assert.NotEqual(t, "cloud-version", *group.Version)
				key, err := cdbm.NewSSHKeyDAO(f.dbSession).GetByID(context.Background(), nil, expected.keyID, nil)
				require.NoError(t, err)
				assert.Equal(t, "existing-key", key.Name)
				associations, count, err := cdbm.NewSSHKeyAssociationDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyAssociationFilterInput{SSHKeyGroupIDs: []uuid.UUID{expected.groupID}},
					cdbp.PageInput{},
					nil,
				)
				require.NoError(t, err)
				assert.Equal(t, 1, count)
				require.Len(t, associations, 1)
				assert.Equal(t, expected.keyAssocID, associations[0].ID)

				otherSiteAssociation, err := cdbm.NewSSHKeyGroupSiteAssociationDAO(f.dbSession).GetByID(
					context.Background(),
					nil,
					expected.otherSiteAssocID,
					nil,
				)
				require.NoError(t, err)
				require.NotNil(t, otherSiteAssociation.Version)
				assert.Equal(t, "other-site-version", *otherSiteAssociation.Version)
			},
		},
		{
			name:       "returns concurrently created active Site association",
			publicKeys: []string{testRecoveredRSAKey},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				siteAssociation := util.TestBuildSSHKeyGroupSiteAssociation(
					t,
					f.dbSession,
					group.ID,
					f.site.ID,
					cutil.GetPtr("site-version"),
					cdbm.SSHKeyGroupSiteAssociationStatusSynced,
					f.tenantUser.ID,
				)
				return expectedState{
					groupID:       group.ID,
					siteAssocID:   siteAssociation.ID,
					wantRecovered: true,
				}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				assert.Equal(t, expected.siteAssocID, recovered.ID)
			},
		},
		{
			name:       "refreshes active Site association when restoring Group",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				ctx := context.Background()
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				siteAssociation := util.TestBuildSSHKeyGroupSiteAssociation(
					t,
					f.dbSession,
					group.ID,
					f.site.ID,
					nil,
					cdbm.SSHKeyGroupSiteAssociationStatusError,
					f.tenantUser.ID,
				)
				siteAssociation, err := cdbm.NewSSHKeyGroupSiteAssociationDAO(f.dbSession).Update(
					ctx,
					nil,
					cdbm.SSHKeyGroupSiteAssociationUpdateInput{
						ID:              siteAssociation.ID,
						IsMissingOnSite: cutil.GetPtr(true),
					},
				)
				require.NoError(t, err)
				require.NoError(t, cdbm.NewSSHKeyGroupDAO(f.dbSession).Delete(ctx, nil, group.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SSHKeyGroup)(nil), group.ID)
				return expectedState{
					groupID:       group.ID,
					siteAssocID:   siteAssociation.ID,
					wantRecovered: true,
				}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				assert.Equal(t, expected.siteAssocID, recovered.ID)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, recovered.Status)
				assert.False(t, recovered.IsMissingOnSite)
			},
		},
		{
			name:       "rejects association when active Group keys differ",
			publicKeys: []string{testRecoveredRSAKey},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				group := createGroup(t, f, groupID, f.tenant, f.tenantUser)
				key := createKey(t, f, f.tenant, f.tenantUser, testRecoveredED25519Key)
				util.TestBuildSSHKeyAssociation(t, f.dbSession, group.ID, key.ID, f.tenantUser.ID)
				return expectedState{groupID: group.ID}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				associations, count, err := cdbm.NewSSHKeyGroupSiteAssociationDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyGroupSiteAssociationFilterInput{
						SSHKeyGroupIDs: []uuid.UUID{expected.groupID},
						SiteID:         &f.site.ID,
					},
					cdbp.PageInput{},
					nil,
				)
				require.NoError(t, err)
				assert.Zero(t, count)
				assert.Empty(t, associations)
			},
		},
		{
			name:       "recovers Group when Tenant lacks Site access",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				require.NoError(t, cdbm.NewAllocationDAO(f.dbSession).Delete(context.Background(), nil, f.allocation.ID))
				return expectedState{groupID: groupID, wantRecovered: true}
			},
		},
		{
			name:       "rejects Group owned by another Tenant",
			publicKeys: []string{testRecoveredED25519Key},
			prepare: func(t *testing.T, f *fixture, groupID uuid.UUID) expectedState {
				otherUser := util.TestBuildUser(t, f.dbSession, uuid.NewString(), []string{"other-org"}, []string{"FORGE_TENANT_ADMIN"})
				otherTenant := util.TestBuildTenant(t, f.dbSession, "Other Tenant", "other-org", nil, otherUser)
				createGroup(t, f, groupID, otherTenant, otherUser)
				return expectedState{groupID: groupID}
			},
			check: func(t *testing.T, f *fixture, reported *corev1.TenantKeyset, expected expectedState, recovered *cdbm.SSHKeyGroupSiteAssociation) {
				associations, count, err := cdbm.NewSSHKeyGroupSiteAssociationDAO(f.dbSession).GetAll(
					context.Background(),
					nil,
					cdbm.SSHKeyGroupSiteAssociationFilterInput{SSHKeyGroupIDs: []uuid.UUID{expected.groupID}},
					cdbp.PageInput{},
					nil,
				)
				require.NoError(t, err)
				assert.Zero(t, count)
				assert.Empty(t, associations)
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			f := setupFixture(t)
			groupID := uuid.New()
			reported := newReportedKeyset(groupID, f.tenant.Org, tc.publicKeys...)
			if tc.mutateReported != nil {
				tc.mutateReported(reported)
			}
			expected := expectedState{groupID: groupID}
			if tc.prepare != nil {
				expected = tc.prepare(t, f, groupID)
			}
			recovered, err := f.manager.createOrUpdateSSHKeyGroupFromSite(context.Background(), f.site, reported)
			require.NoError(t, err)
			if expected.wantRecovered {
				require.NotNil(t, recovered)
				assert.Equal(t, groupID, recovered.SSHKeyGroupID)
				assert.Equal(t, f.site.ID, recovered.SiteID)
				assert.Equal(t, reported.Version, *recovered.Version)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, recovered.Status)
				if expected.wantIdempotent {
					repeated, repeatErr := f.manager.createOrUpdateSSHKeyGroupFromSite(context.Background(), f.site, reported)
					require.NoError(t, repeatErr)
					require.NotNil(t, repeated)
					assert.Equal(t, recovered.ID, repeated.ID)
				}
			} else {
				assert.Nil(t, recovered)
			}
			if tc.check != nil {
				tc.check(t, f, reported, expected, recovered)
			}
		})
	}
}

func TestManageSSHKeyGroup_getTenantKeysetDetailsFromSite(t *testing.T) {
	siteID := uuid.New()
	firstGroupID := uuid.New()
	secondGroupID := uuid.New()
	tenantOrg := "detail-lookup-tenant"
	firstIdentifier := &corev1.TenantKeysetIdentifier{
		OrganizationId: tenantOrg,
		KeysetId:       firstGroupID.String(),
	}
	secondIdentifier := &corev1.TenantKeysetIdentifier{
		OrganizationId: tenantOrg,
		KeysetId:       secondGroupID.String(),
	}
	detailedKeyset := func(identifier *corev1.TenantKeysetIdentifier, version string) *corev1.TenantKeyset {
		return &corev1.TenantKeyset{
			KeysetIdentifier: identifier,
			KeysetContent: &corev1.TenantKeysetContent{PublicKeys: []*corev1.TenantPublicKey{{
				PublicKey: testRecoveredED25519Key,
			}}},
			Version: version,
		}
	}

	widePage := make([]*corev1.TenantKeysetIdentifier, 60)
	widePageResponse := &corev1.TenantKeySetList{}
	widePageVersions := map[string]string{}
	widePageFirstBatchVersions := map[string]string{}
	for i := range widePage {
		widePage[i] = &corev1.TenantKeysetIdentifier{OrganizationId: tenantOrg, KeysetId: uuid.NewString()}
		version := fmt.Sprintf("wide-page-version-%d", i)
		widePageResponse.Keyset = append(widePageResponse.Keyset, detailedKeyset(widePage[i], version))
		widePageVersions[getTenantKeysetKey(widePage[i])] = version
		if i < tenantKeysetDetailBatchSize {
			widePageFirstBatchVersions[getTenantKeysetKey(widePage[i])] = version
		}
	}

	tests := []struct {
		name        string
		identifiers []*corev1.TenantKeysetIdentifier
		response    *corev1.TenantKeySetList
		// failingBatch is the 1-based batch whose result fails. Zero fails none.
		failingBatch    int
		addUnknownField bool
		wantErr         bool
		wantVersions    map[string]string
		wantBatchSizes  []int
	}{
		{
			name:        "returns batched details by identifier",
			identifiers: []*corev1.TenantKeysetIdentifier{firstIdentifier, secondIdentifier},
			response: &corev1.TenantKeySetList{Keyset: []*corev1.TenantKeyset{
				detailedKeyset(secondIdentifier, "second-detailed-version"),
				detailedKeyset(firstIdentifier, "first-detailed-version"),
			}},
			addUnknownField: true,
			wantVersions: map[string]string{
				getTenantKeysetKey(firstIdentifier):  "first-detailed-version",
				getTenantKeysetKey(secondIdentifier): "second-detailed-version",
			},
			wantBatchSizes: []int{2},
		},
		{
			name:           "splits a page above the batch size",
			identifiers:    widePage,
			response:       widePageResponse,
			wantVersions:   widePageVersions,
			wantBatchSizes: []int{25, 25, 10},
		},
		{
			name:        "returns available details when Core omits a keyset",
			identifiers: []*corev1.TenantKeysetIdentifier{firstIdentifier, secondIdentifier},
			response: &corev1.TenantKeySetList{Keyset: []*corev1.TenantKeyset{
				detailedKeyset(firstIdentifier, "first-detailed-version"),
			}},
			wantVersions: map[string]string{
				getTenantKeysetKey(firstIdentifier): "first-detailed-version",
			},
			wantBatchSizes: []int{2},
		},
		{
			name:           "returns the proxy failure",
			identifiers:    []*corev1.TenantKeysetIdentifier{firstIdentifier},
			response:       &corev1.TenantKeySetList{},
			failingBatch:   1,
			wantErr:        true,
			wantBatchSizes: []int{1},
		},
		{
			name:           "keeps the batches before a failed batch",
			identifiers:    widePage,
			response:       widePageResponse,
			failingBatch:   2,
			wantErr:        true,
			wantVersions:   widePageFirstBatchVersions,
			wantBatchSizes: []int{25, 25},
		},
		{
			name:         "does not start a workflow for an empty request",
			wantVersions: map[string]string{},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			temporalClient := &tmocks.Client{}
			siteClientPool := sc.NewClientPool(nil)
			siteClientPool.IDClientMap[siteID.String()] = temporalClient

			// Each request is answered with the keysets Core holds for that batch.
			var requested [][]*corev1.TenantKeysetIdentifier
			var batchContexts []context.Context
			workflowRun := &tmocks.WorkflowRun{}
			for batchIndex := range tc.wantBatchSizes {
				var getErr error
				if batchIndex+1 == tc.failingBatch {
					getErr = fmt.Errorf("core proxy failure")
				}
				workflowRun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
					assert.True(t, args.Get(0) == batchContexts[len(batchContexts)-1], "the result is read under the context of its batch")
					batchResponse := &corev1.TenantKeySetList{}
					for _, keyset := range tc.response.GetKeyset() {
						if slices.ContainsFunc(requested[len(requested)-1], func(identifier *corev1.TenantKeysetIdentifier) bool {
							return getTenantKeysetKey(identifier) == getTenantKeysetKey(keyset.GetKeysetIdentifier())
						}) {
							batchResponse.Keyset = append(batchResponse.Keyset, keyset)
						}
					}
					responseJSON, err := protojson.Marshal(batchResponse)
					require.NoError(t, err)
					if tc.addUnknownField {
						responseJSON = []byte(strings.TrimSuffix(string(responseJSON), "}") + `,"futureField":"ignored"}`)
					}
					args.Get(1).(*grpcproxy.Response).ResponseJSON = responseJSON
				}).Return(getErr).Once()
			}
			if len(tc.wantBatchSizes) > 0 {
				temporalClient.On(
					"ExecuteWorkflow",
					mock.Anything,
					mock.MatchedBy(func(options client.StartWorkflowOptions) bool {
						return strings.HasPrefix(options.ID, "site-ssh-key-group-get-") &&
							options.TaskQueue == queue.SiteTaskQueue &&
							options.WorkflowExecutionTimeout == grpcproxy.WorkflowExecutionTimeout
					}),
					grpcproxy.Core.WorkflowName,
					mock.MatchedBy(func(request grpcproxy.Request) bool {
						return request.FullMethod == corev1.Forge_FindTenantKeysetsByIds_FullMethodName
					}),
				).Run(func(args mock.Arguments) {
					var decoded corev1.TenantKeysetsByIdsRequest
					require.NoError(t, protojson.Unmarshal(args.Get(3).(grpcproxy.Request).RequestJSON, &decoded))
					assert.True(t, decoded.GetIncludeKeyData())
					requested = append(requested, decoded.GetKeysetIds())
					// Each batch has its own timeout, released before the next batch starts.
					for _, earlier := range batchContexts {
						assert.Error(t, earlier.Err(), "the context of an earlier batch is still open")
					}
					batchContext := args.Get(0).(context.Context)
					_, hasDeadline := batchContext.Deadline()
					assert.True(t, hasDeadline)
					batchContexts = append(batchContexts, batchContext)
				}).Return(workflowRun, nil).Times(len(tc.wantBatchSizes))
			}

			manager := ManageSSHKeyGroup{siteClientPool: siteClientPool}
			got, err := manager.getTenantKeysetDetailsFromSite(context.Background(), siteID, tc.identifiers)
			assert.Equal(t, tc.wantErr, err != nil)
			require.Len(t, got, len(tc.wantVersions))
			for key, wantVersion := range tc.wantVersions {
				require.Contains(t, got, key)
				assert.Equal(t, wantVersion, got[key].GetVersion())
			}
			for _, batchContext := range batchContexts {
				assert.Error(t, batchContext.Err(), "a batch context is still open after the call")
			}

			// The batches carry each identifier once, in order, through a failed batch.
			var gotBatchSizes []int
			var gotKeys, wantKeys []string
			for _, batch := range requested {
				gotBatchSizes = append(gotBatchSizes, len(batch))
				for _, identifier := range batch {
					gotKeys = append(gotKeys, getTenantKeysetKey(identifier))
				}
			}
			for _, identifier := range tc.identifiers[:len(gotKeys)] {
				wantKeys = append(wantKeys, getTenantKeysetKey(identifier))
			}
			assert.Equal(t, tc.wantBatchSizes, gotBatchSizes)
			assert.Equal(t, wantKeys, gotKeys)

			temporalClient.AssertExpectations(t)
			workflowRun.AssertExpectations(t)
		})
	}
}

func TestManageSSHKeyGroup_UpdateSSHKeyGroupsInDB(t *testing.T) {
	ctx := context.Background()

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)

	st := util.TestBuildSite(t, dbSession, ip, "test-site", cdbm.SiteStatusRegistered, nil, ipu)
	st2 := util.TestBuildSite(t, dbSession, ip, "test-site2", cdbm.SiteStatusRegistered, nil, ipu)

	// Build SSHKeyGroup1
	skg1 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-1", tnOrg, cutil.GetPtr("test1"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg1)

	// Build SSHKeyGroupSiteAssociation1
	skgsa1 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg1.ID, st.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa1)

	// Build SSHKeyGroup2
	skg2 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-2", tnOrg, cutil.GetPtr("test2"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg1)

	// Build SSHKeyGroupSiteAssociation2
	skgsa2 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg2.ID, st.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
	assert.NotNil(t, skgsa2)

	// Build SSHKeyGroup3
	skg3 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-3", tnOrg, cutil.GetPtr("test3"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg3)

	// Build SSHKeyGroupSiteAssociation3
	skgsa3 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg3.ID, st.ID, cutil.GetPtr("1135"), cdbm.SSHKeyGroupSiteAssociationStatusDeleting, tnu.ID)
	assert.NotNil(t, skgsa3)

	// Build SSHKeyGroup4
	skg4 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-4", tnOrg, cutil.GetPtr("test4"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg4)

	// Build SSHKeyGroupSiteAssociation4
	skgsa4 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg4.ID, st.ID, cutil.GetPtr("1135"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa4)

	// Build SSHKeyGroup5
	skg5 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-5", tnOrg, cutil.GetPtr("test5"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg5)

	// Build SSHKeyGroupSiteAssociation5
	skgsa5 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg5.ID, st.ID, cutil.GetPtr("1136"), cdbm.SSHKeyGroupSiteAssociationStatusError, tnu.ID)
	assert.NotNil(t, skgsa5)

	// Build SSHKeyGroup6
	skg6 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-6", tnOrg, cutil.GetPtr("test6"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg6)

	// Build SSHKeyGroupSiteAssociation6
	skgsa6 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg6.ID, st.ID, cutil.GetPtr("1137"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
	assert.NotNil(t, skgsa6)
	// Set created earlier than the inventory receipt interval
	_, err := dbSession.DB.Exec("UPDATE ssh_key_group_site_association SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), skgsa6.ID.String())
	assert.NoError(t, err)

	// Build SSHKeyGroup7
	skg7 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-7", tnOrg, cutil.GetPtr("test7"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg7)

	// Build SSHKeyGroupSiteAssociation7
	skgsa7 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg7.ID, st.ID, cutil.GetPtr("1138"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
	assert.NotNil(t, skgsa7)

	skgsaDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
	skgsa7, err = skgsaDAO.Update(ctx, nil, cdbm.SSHKeyGroupSiteAssociationUpdateInput{
		ID:              skgsa7.ID,
		Status:          cutil.GetPtr(cdbm.SSHKeyGroupSiteAssociationStatusError),
		IsMissingOnSite: cutil.GetPtr(true),
	})
	assert.NoError(t, err)

	// Build SSHKeyGroup8
	skg8 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-8", tnOrg, cutil.GetPtr("test7"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusDeleting, tnu.ID)
	assert.NotNil(t, skg8)

	// Build SSHKeyGroupSiteAssociation8
	skgsa8 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg8.ID, st.ID, cutil.GetPtr("1138"), cdbm.SSHKeyGroupSiteAssociationStatusDeleting, tnu.ID)
	assert.NotNil(t, skgsa8)

	// Build Subnet inventory that is paginated
	// Generate data for 34 Subnets reported from Site Agent while Cloud has 38 Subnets
	pagedSSHKeyGroups := []*cdbm.SSHKeyGroup{}
	pagedInvSSHKeyGroupIDs := []string{}
	var pagedUnreportedSkgsa *cdbm.SSHKeyGroupSiteAssociation
	for i := 0; i < 38; i++ {
		keyGroup := util.TestBuildSSHKeyGroup(t, dbSession, fmt.Sprintf("test-sshkeygroup-paged-%d", i), tnOrg, cutil.GetPtr("description"), tn.ID, cutil.GetPtr("122346"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
		// Update creation timestamp to be earlier than inventory processing interval
		_, err = dbSession.DB.Exec("UPDATE sshkey_group SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), keyGroup.ID.String())
		assert.NoError(t, err)
		pagedSSHKeyGroups = append(pagedSSHKeyGroups, keyGroup)
		pagedInvSSHKeyGroupIDs = append(pagedInvSSHKeyGroupIDs, keyGroup.ID.String())

		skgsa := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, keyGroup.ID, st2.ID, cutil.GetPtr("1138"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
		assert.NotNil(t, skgsa)
		_, err := dbSession.DB.Exec("UPDATE ssh_key_group_site_association SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), skgsa.ID.String())
		assert.NoError(t, err)
		// The Site reports only the first 34, so this one is absent from every page.
		if i == 37 {
			pagedUnreportedSkgsa = skgsa
		}
	}

	pagedCtrlSSHKeyGroups := []*corev1.TenantKeyset{}
	for i := 0; i < 34; i++ {
		ctrlIns := &corev1.TenantKeyset{
			KeysetIdentifier: &corev1.TenantKeysetIdentifier{
				OrganizationId: pagedSSHKeyGroups[i].Org,
				KeysetId:       pagedSSHKeyGroups[i].ID.String(),
			},
			Version: *pagedSSHKeyGroups[i].Version,
		}

		pagedCtrlSSHKeyGroups = append(pagedCtrlSSHKeyGroups, ctrlIns)
	}
	recoveredInventoryGroupIDs := []uuid.UUID{uuid.New(), uuid.New()}

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx                  context.Context
		siteID               uuid.UUID
		sshKeyGroupInventory *corev1.SSHKeyGroupInventory
	}

	tests := []struct {
		name            string
		fields          fields
		args            args
		syncingKeyset   *cdbm.SSHKeyGroupSiteAssociation
		outOfSyncKeyset *cdbm.SSHKeyGroupSiteAssociation
		deletingKeyset  *cdbm.SSHKeyGroupSiteAssociation
		errorKeyset     *cdbm.SSHKeyGroupSiteAssociation
		missingKeyset   *cdbm.SSHKeyGroupSiteAssociation
		restoredKeyset  *cdbm.SSHKeyGroupSiteAssociation
		deletedKeyset   *cdbm.SSHKeyGroupSiteAssociation
		// unreportedKeyset is an association the Site never reports, so whether it ends up
		// flagged missing is decided purely by whether the page could run the sweep.
		unreportedKeyset      *cdbm.SSHKeyGroupSiteAssociation
		wantUnreportedMissing bool
		recoveredKeysetIDs    []uuid.UUID
		wantErr               bool
		expectedAssocChange   int
	}{
		{
			name: "test SSHKeyGroupinventory processing error, non-existent Site",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: uuid.New(),
				sshKeyGroupInventory: &corev1.SSHKeyGroupInventory{
					TenantKeysets: []*corev1.TenantKeyset{
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: "1234",
							},
							Version: "1234",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: "1235",
							},
							Version: "1235",
						},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test SSHKeyGroupinventory processing success",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				sshKeyGroupInventory: &corev1.SSHKeyGroupInventory{
					TenantKeysets: []*corev1.TenantKeyset{
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: skgsa1.SSHKeyGroupID.String(),
							},
							Version: "1234",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: skgsa2.SSHKeyGroupID.String(),
							},
							Version: "1234",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: skgsa3.SSHKeyGroupID.String(),
							},
							Version: "1135",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: skgsa5.SSHKeyGroupID.String(),
							},
							Version: "1136",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								KeysetId: skgsa7.SSHKeyGroupID.String(),
							},
							Version: "1138",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								OrganizationId: tn.Org,
								KeysetId:       recoveredInventoryGroupIDs[0].String(),
							},
							Version: "recovered-version-0",
						},
						{
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								OrganizationId: tn.Org,
								KeysetId:       recoveredInventoryGroupIDs[1].String(),
							},
							Version: "recovered-version-1",
						},
						{
							// No Tenant owns this org, so the keyset cannot be recovered
							// and its key data must not be fetched from the Site.
							KeysetIdentifier: &corev1.TenantKeysetIdentifier{
								OrganizationId: "ssh-key-group-unknown-org",
								KeysetId:       uuid.NewString(),
							},
							Version: "unrecoverable-version",
						},
					},
				},
			},
			syncingKeyset:       skgsa1,
			outOfSyncKeyset:     skgsa2, // State change
			deletingKeyset:      skgsa3,
			errorKeyset:         skgsa5, // State change
			missingKeyset:       skgsa6, // State change
			restoredKeyset:      skgsa7,
			deletedKeyset:       skgsa8,
			recoveredKeysetIDs:  recoveredInventoryGroupIDs,
			wantErr:             false,
			expectedAssocChange: 5,
		},
		{
			// An earlier page says nothing about what the Site is missing, even when it
			// carries the full ID list, so nothing may be marked missing from it.
			name: "test paged SSHKeyGroup inventory processing, earlier page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				sshKeyGroupInventory: &corev1.SSHKeyGroupInventory{
					TenantKeysets: pagedCtrlSSHKeyGroups[0:10],
					Timestamp:     timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvSSHKeyGroupIDs[0:34],
					},
				},
			},
			unreportedKeyset:      pagedUnreportedSkgsa,
			wantUnreportedMissing: false,
			expectedAssocChange:   0,
		},
		{
			name: "test paged SSHKeyGroup inventory processing, last page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				sshKeyGroupInventory: &corev1.SSHKeyGroupInventory{
					TenantKeysets: pagedCtrlSSHKeyGroups[30:34],
					Timestamp:     timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 4,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvSSHKeyGroupIDs[0:34],
					},
				},
			},
			unreportedKeyset:      pagedUnreportedSkgsa,
			wantUnreportedMissing: true,
			expectedAssocChange:   4,
		},
		{
			// A final page with no list is a Site Agent that sends it elsewhere, which is
			// not evidence that anything was removed from the Site.
			name: "test paged SSHKeyGroup inventory processing, last page without item IDs",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				sshKeyGroupInventory: &corev1.SSHKeyGroupInventory{
					TenantKeysets: pagedCtrlSSHKeyGroups[30:34],
					Timestamp:     timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 4,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
					},
				},
			},
			expectedAssocChange: 0,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageSSHKeyGroup{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			// Mock the "UpdateSSHKeyGroupInventory" workflow
			mtc := &tmocks.Client{}
			mv.siteClientPool.IDClientMap[tt.args.siteID.String()] = mtc

			testWorkflowID := "test-workflowid"
			testRunID := "test-runid"

			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return(testWorkflowID)
			mockWorkflowRun.On("GetRunID").Return(testRunID)
			mockWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(nil)
			mockWorkflowRun.On("GetWithOptions", mock.Anything, mock.Anything).Return(nil)

			if len(tt.recoveredKeysetIDs) > 0 {
				detailedResponse := &corev1.TenantKeySetList{}
				for index, recoveredKeysetID := range tt.recoveredKeysetIDs {
					detailedResponse.Keyset = append(detailedResponse.Keyset, &corev1.TenantKeyset{
						KeysetIdentifier: &corev1.TenantKeysetIdentifier{
							OrganizationId: tn.Org,
							KeysetId:       recoveredKeysetID.String(),
						},
						KeysetContent: &corev1.TenantKeysetContent{PublicKeys: []*corev1.TenantPublicKey{{
							PublicKey: testRecoveredED25519Key,
						}}},
						Version: fmt.Sprintf("recovered-version-%d", index),
					})
				}
				detailedResponseJSON, marshalErr := protojson.Marshal(detailedResponse)
				require.NoError(t, marshalErr)

				detailRun := &tmocks.WorkflowRun{}
				detailRun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
					args.Get(1).(*grpcproxy.Response).ResponseJSON = detailedResponseJSON
				}).Return(nil).Once()
				mtc.On(
					"ExecuteWorkflow",
					mock.Anything,
					mock.Anything,
					grpcproxy.Core.WorkflowName,
					mock.MatchedBy(func(request grpcproxy.Request) bool {
						var decoded corev1.TenantKeysetsByIdsRequest
						decodeErr := protojson.Unmarshal(request.RequestJSON, &decoded)
						if request.FullMethod != corev1.Forge_FindTenantKeysetsByIds_FullMethodName ||
							decodeErr != nil {
							return false
						}
						if !decoded.GetIncludeKeyData() ||
							len(decoded.GetKeysetIds()) != len(tt.recoveredKeysetIDs) {
							return false
						}
						requestedKeysets := make(map[string]bool, len(decoded.GetKeysetIds()))
						for _, identifier := range decoded.GetKeysetIds() {
							if identifier.GetOrganizationId() != tn.Org {
								return false
							}
							requestedKeysets[identifier.GetKeysetId()] = true
						}
						if len(requestedKeysets) != len(tt.recoveredKeysetIDs) {
							return false
						}
						for _, recoveredKeysetID := range tt.recoveredKeysetIDs {
							if !requestedKeysets[recoveredKeysetID.String()] {
								return false
							}
						}
						return true
					}),
				).Return(detailRun, nil).Once()
			}

			mtc.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything, mock.Anything).Return(mockWorkflowRun, nil)

			skgStrIDs, err := mv.UpdateSSHKeyGroupsInDB(tt.args.ctx, tt.args.siteID, tt.args.sshKeyGroupInventory)
			assert.Equal(t, tt.wantErr, err != nil)

			detailLookupCount := 0
			for _, call := range mtc.Calls {
				if call.Method == "ExecuteWorkflow" && call.Arguments.Get(2) == grpcproxy.Core.WorkflowName {
					detailLookupCount++
				}
			}
			if len(tt.recoveredKeysetIDs) == 0 {
				assert.Zero(t, detailLookupCount)
			} else {
				assert.Equal(t, 1, detailLookupCount)
			}

			if tt.wantErr {
				return
			}

			// Verify the expected number of associations changed during inventory processing.
			assert.Equal(t, tt.expectedAssocChange, len(skgStrIDs))

			sshKeyGroupDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
			// Check that SSHKeyGroupstatus was updated in DB
			// SyncSSHKeyGroupViaSiteAgent is synchronous: it waits for the workflow to complete.
			// The mock workflow completes immediately with success, so status becomes Synced.
			if tt.syncingKeyset != nil {
				updatedKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.syncingKeyset.ID, nil)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, updatedKeyset.Status)
			}

			if tt.outOfSyncKeyset != nil {
				outOfSyncKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.outOfSyncKeyset.ID, nil)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, outOfSyncKeyset.Status)
			}

			if tt.deletingKeyset != nil {
				deletingKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.deletingKeyset.ID, nil)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusDeleting, deletingKeyset.Status)
			}

			if tt.errorKeyset != nil {
				errorKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.errorKeyset.ID, nil)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, errorKeyset.Status)
			}

			if tt.missingKeyset != nil {
				missingKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.missingKeyset.ID, nil)
				assert.True(t, missingKeyset.IsMissingOnSite)
				// SyncSSHKeyGroupViaSiteAgent is synchronous; mock completes successfully → Synced
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, missingKeyset.Status)
			}

			if tt.restoredKeyset != nil {
				restoredKeyset, _ := sshKeyGroupDAO.GetByID(ctx, nil, tt.restoredKeyset.ID, nil)
				assert.False(t, restoredKeyset.IsMissingOnSite)
				assert.Equal(t, cdbm.SSHKeyGroupSiteAssociationStatusSynced, restoredKeyset.Status)
			}

			if tt.unreportedKeyset != nil {
				unreportedKeyset, derr := sshKeyGroupDAO.GetByID(ctx, nil, tt.unreportedKeyset.ID, nil)
				assert.NoError(t, derr)
				assert.Equal(t, tt.wantUnreportedMissing, unreportedKeyset.IsMissingOnSite)
			}

			if tt.deletedKeyset != nil {
				_, err = sshKeyGroupDAO.GetByID(ctx, nil, tt.deletedKeyset.ID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
				// Parent SSHKeyGroup should be deleted as it was in deleting state
				skgDAO := cdbm.NewSSHKeyGroupDAO(dbSession)
				_, err = skgDAO.GetByID(ctx, nil, tt.deletedKeyset.SSHKeyGroupID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
			}

			for index, recoveredKeysetID := range tt.recoveredKeysetIDs {
				recoveredGroup, derr := cdbm.NewSSHKeyGroupDAO(dbSession).GetByID(ctx, nil, recoveredKeysetID, nil)
				require.NoError(t, derr)
				assert.Equal(t, cdbm.SSHKeyGroupStatusSynced, recoveredGroup.Status)
				recoveredAssociation, derr := sshKeyGroupDAO.GetBySSHKeyGroupIDAndSiteID(ctx, nil, recoveredGroup.ID, tt.args.siteID, nil)
				require.NoError(t, derr)
				assert.Equal(t, fmt.Sprintf("recovered-version-%d", index), *recoveredAssociation.Version)
				recoveredKeys, count, derr := cdbm.NewSSHKeyDAO(dbSession).GetAll(
					ctx,
					nil,
					cdbm.SSHKeyFilterInput{SSHKeyGroupIDs: []uuid.UUID{recoveredGroup.ID}},
					cdbp.PageInput{},
					nil,
				)
				require.NoError(t, derr)
				assert.Equal(t, 1, count)
				assert.Len(t, recoveredKeys, 1)
			}
		})
	}
}

// A failed recovery detail batch must not cost the groups of the batches before it,
// including a group that Core returns without keys.
func TestManageSSHKeyGroup_UpdateSSHKeyGroupsInDB_RecoversBatchesBeforeAFailedBatch(t *testing.T) {
	ctx := context.Background()

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, []string{"FORGE_PROVIDER_ADMIN"})
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, []string{"FORGE_TENANT_ADMIN"})
	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)

	st := util.TestBuildSite(t, dbSession, ip, "test-site", cdbm.SiteStatusRegistered, nil, ipu)

	// The page holds one group more than a detail batch. Core answers the first batch,
	// where the first group has no keys, and fails the second batch.
	inventory := &corev1.SSHKeyGroupInventory{}
	firstBatchResponse := &corev1.TenantKeySetList{}
	var firstBatchGroupIDs []uuid.UUID
	for i := range tenantKeysetDetailBatchSize + 1 {
		groupID := uuid.New()
		identifier := &corev1.TenantKeysetIdentifier{OrganizationId: tn.Org, KeysetId: groupID.String()}
		version := fmt.Sprintf("recovered-version-%d", i)
		inventory.TenantKeysets = append(inventory.TenantKeysets, &corev1.TenantKeyset{
			KeysetIdentifier: identifier,
			Version:          version,
		})
		if i == tenantKeysetDetailBatchSize {
			continue
		}
		detailedKeyset := &corev1.TenantKeyset{
			KeysetIdentifier: identifier,
			KeysetContent:    &corev1.TenantKeysetContent{},
			Version:          version,
		}
		if i > 0 {
			detailedKeyset.KeysetContent.PublicKeys = []*corev1.TenantPublicKey{{PublicKey: testRecoveredED25519Key}}
		}
		firstBatchResponse.Keyset = append(firstBatchResponse.Keyset, detailedKeyset)
		firstBatchGroupIDs = append(firstBatchGroupIDs, groupID)
	}
	lastGroupID := uuid.MustParse(inventory.TenantKeysets[tenantKeysetDetailBatchSize].GetKeysetIdentifier().GetKeysetId())
	firstBatchResponseJSON, err := protojson.Marshal(firstBatchResponse)
	require.NoError(t, err)

	firstBatchRun := &tmocks.WorkflowRun{}
	firstBatchRun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = firstBatchResponseJSON
	}).Return(nil).Once()
	secondBatchRun := &tmocks.WorkflowRun{}
	secondBatchRun.On("Get", mock.Anything, mock.Anything).Return(context.DeadlineExceeded).Once()

	temporalClient := &tmocks.Client{}
	temporalClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Return(firstBatchRun, nil).Once()
	temporalClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Return(secondBatchRun, nil).Once()
	siteClientPool := sc.NewClientPool(nil)
	siteClientPool.IDClientMap[st.ID.String()] = temporalClient

	manager := ManageSSHKeyGroup{dbSession: dbSession, siteClientPool: siteClientPool}
	_, err = manager.UpdateSSHKeyGroupsInDB(ctx, st.ID, inventory)
	require.NoError(t, err)

	skgsaDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
	for i, groupID := range firstBatchGroupIDs {
		association, derr := skgsaDAO.GetBySSHKeyGroupIDAndSiteID(ctx, nil, groupID, st.ID, nil)
		require.NoError(t, derr, "group %d of the first batch is not recovered", i)
		assert.Equal(t, fmt.Sprintf("recovered-version-%d", i), *association.Version)
	}
	_, derr := skgsaDAO.GetBySSHKeyGroupIDAndSiteID(ctx, nil, lastGroupID, st.ID, nil)
	assert.ErrorIs(t, derr, cdb.ErrDoesNotExist)

	temporalClient.AssertExpectations(t)
	firstBatchRun.AssertExpectations(t)
	secondBatchRun.AssertExpectations(t)
}

func TestManageSSHKeyGroup_DeleteSSHKeyGroupViaSiteAgent(t *testing.T) {
	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx                        context.Context
		siteID                     uuid.UUID
		sshKeyGroupSiteAssociation *cdbm.SSHKeyGroupSiteAssociation
		deleteRequest              *corev1.DeleteTenantKeysetRequest
	}

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st1)

	// Build SSHKeyGroup1
	skg1 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-1", tnOrg, cutil.GetPtr("test1"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	assert.NotNil(t, skg1)

	// Build SSHKeyGroupSiteAssociation1
	skgsa1 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg1.ID, st1.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusDeleting, tnu.ID)
	assert.NotNil(t, skgsa1)

	sshKey1 := util.TestBuildSSHKey(t, dbSession, "test1", tn, "test1", tnu)
	assert.NotNil(t, sshKey1)

	sshKey2 := util.TestBuildSSHKey(t, dbSession, "test2", tn, "test2", tnu)
	assert.NotNil(t, sshKey2)

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	tests := []struct {
		name           string
		fields         fields
		args           args
		want           error
		wantErr        bool
		expectDeletion bool
	}{
		{
			name: "test SSHKeyGroupSiteAssociation delete activity from site agent successfully",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:                        context.Background(),
				siteID:                     st1.ID,
				sshKeyGroupSiteAssociation: skgsa1,
				deleteRequest: &corev1.DeleteTenantKeysetRequest{
					KeysetIdentifier: &corev1.TenantKeysetIdentifier{
						KeysetId:       skgsa1.SSHKeyGroupID.String(),
						OrganizationId: skg1.Org,
					},
				},
			},
			want: nil,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageSSHKeyGroup{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			mtc := &tmocks.Client{}
			mv.siteClientPool.IDClientMap[tt.args.siteID.String()] = mtc

			testWorkflowID := "test-workflowid"
			testRunID := "test-runid"

			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return(testWorkflowID).Times(4)
			mockWorkflowRun.On("GetRunID").Return(testRunID).Times(4)
			mockWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(nil).Times(2)
			mockWorkflowRun.On("GetWithOptions", mock.Anything, mock.Anything).Return(nil).Times(2)

			mtc.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, tt.args.deleteRequest).Return(mockWorkflowRun, nil).Once()

			err := mv.DeleteSSHKeyGroupViaSiteAgent(tt.args.ctx, tt.args.siteID, tt.args.sshKeyGroupSiteAssociation.SSHKeyGroupID)
			if (err != nil) != tt.wantErr {
				t.Errorf("ManageVpc.DeleteSSHKeyGroupViaSiteAgent() error = %v, wantErr %v", err, tt.wantErr)
				return
			}

			// Check if the SSHKeyGroupSiteAssociation was updated or deleted in the DB, we will check for `deleting`
			skgsaDAO := cdbm.NewSSHKeyGroupSiteAssociationDAO(dbSession)
			dskgsa, err := skgsaDAO.GetByID(context.Background(), nil, tt.args.sshKeyGroupSiteAssociation.ID, nil)
			if tt.expectDeletion {
				assert.Equal(t, cdb.ErrDoesNotExist, err)
			} else {
				assert.Nil(t, err)
				assert.Equal(t, dskgsa.Status, cdbm.SSHKeyGroupSiteAssociationStatusDeleting)
			}
		})
	}
}

func TestNewManageSSHKeyGroup(t *testing.T) {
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
		want ManageSSHKeyGroup
	}{
		{
			name: "test new ManageSSHKeyGroup instantiation",
			args: args{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
			want: ManageSSHKeyGroup{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := NewManageSSHKeyGroup(tt.args.dbSession, tt.args.siteClientPool); !reflect.DeepEqual(got, tt.want) {
				t.Errorf("NewManageSSHKeyGroup() = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestSSHKeyAssociationNoPaginator(t *testing.T) {
	// Check that paginator doesn't affect synchronization of SSH keys
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)
	assert.NotNil(t, tnu)

	tn := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	site := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, site)

	// Build SSHKeyGroup
	skg := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup", tnOrg, cutil.GetPtr("test1"), tn.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg)

	// Build number of ssh keys paginator + 1.
	expectedKeysNumber := cdbp.DefaultLimit + 1
	for i := 0; i < expectedKeysNumber; i++ {
		name := fmt.Sprintf("test%v", i)
		sshKey := util.TestBuildSSHKey(t, dbSession, name, tn, name, tnu)
		assert.NotNil(t, sshKey)
		ska := util.TestBuildSSHKeyAssociation(t, dbSession, skg.ID, sshKey.ID, tnu.ID)
		assert.NotNil(t, ska)
	}

	skgsaVersion := cutil.GetPtr("122345")
	skgsa := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg.ID, site.ID, skgsaVersion, cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa)

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	mv := ManageSSHKeyGroup{
		dbSession:      dbSession,
		siteClientPool: tSiteClientPool,
	}

	mtc := &tmocks.Client{}
	mv.siteClientPool.IDClientMap[site.ID.String()] = mtc

	testWorkflowID := "test-workflowid"
	testRunID := "test-runid"

	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return(testWorkflowID).Times(4)
	mockWorkflowRun.On("GetRunID").Return(testRunID).Times(4)
	mockWorkflowRun.On("Get", mock.Anything, mock.Anything).Return(nil).Times(2)
	mockWorkflowRun.On("GetWithOptions", mock.Anything, mock.Anything).Return(nil).Times(2)
	mtc.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).
		Run(func(args mock.Arguments) {
			switch req := args.Get(3).(type) {
			case *corev1.CreateTenantKeysetRequest:
				assert.Len(t, req.KeysetContent.PublicKeys, expectedKeysNumber)
			default:
				t.Fatalf("unexpected workflow request type %T", req)
			}
		}).Return(mockWorkflowRun, nil)

	err := mv.SyncSSHKeyGroupViaSiteAgent(context.Background(), site.ID, skg.ID, *skgsaVersion)
	assert.NoError(t, err)
}
