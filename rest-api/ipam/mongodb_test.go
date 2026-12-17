/*
 * SPDX-FileCopyrightText: Copyright (c) 2020 The metal-stack Authors
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: MIT AND Apache-2.0
 */

package ipam

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/url"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"go.mongodb.org/mongo-driver/v2/bson"
	"go.mongodb.org/mongo-driver/v2/event"
	"go.mongodb.org/mongo-driver/v2/mongo"
	"go.mongodb.org/mongo-driver/v2/mongo/options"
)

func TestMongoHTTPClient(t *testing.T) {
	defaultErr := errors.New("process HTTP transport")
	explicitErr := errors.New("explicit HTTP transport")
	originalTransport := http.DefaultTransport
	// Proxy errors occur before dialing, so these requests never reach the network.
	http.DefaultTransport = &http.Transport{Proxy: func(*http.Request) (*url.URL, error) { return nil, defaultErr }}
	t.Cleanup(func() { http.DefaultTransport = originalTransport })
	explicitClient := &http.Client{
		Transport: &http.Transport{Proxy: func(*http.Request) (*url.URL, error) { return nil, explicitErr }},
	}
	cases := []struct {
		name   string
		client *http.Client
		want   error
	}{
		{name: "process default", want: defaultErr},
		{name: "explicit client", client: explicitClient, want: explicitErr},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			copied := copyMongoClientOptions(&options.ClientOptions{HTTPClient: tc.client})
			_, err := copied.HTTPClient.Get("http://unused.invalid/")
			require.ErrorIs(t, err, tc.want)
		})
	}
}

func TestNewMongo(t *testing.T) {
	canceled, cancel := context.WithCancel(t.Context())
	cancel()
	cases := []struct {
		name          string
		ctx           context.Context
		clientOptions *options.ClientOptions
		check         func(*testing.T, error)
	}{
		{
			name:          "invalid URI",
			ctx:           t.Context(),
			clientOptions: options.Client().ApplyURI("https://localhost"),
			check: func(t *testing.T, err error) {
				require.ErrorContains(t, err, "scheme")
			},
		},
		{
			name: "invalid authentication options",
			ctx:  t.Context(),
			clientOptions: options.Client().SetAuth(options.Credential{
				AuthMechanism: "PLAIN",
				Username:      "invalid\x00username",
			}),
			check: func(t *testing.T, err error) {
				require.ErrorContains(t, err, "NUL characters")
			},
		},
		{
			name:          "canceled connection check",
			ctx:           canceled,
			clientOptions: options.Client().SetHosts([]string{"127.0.0.1:1"}).SetServerSelectionTimeout(time.Second),
			check: func(t *testing.T, err error) {
				require.ErrorIs(t, err, context.Canceled)
			},
		},
		{
			name: "AWS authentication with default HTTP client",
			ctx:  canceled,
			clientOptions: &options.ClientOptions{
				Hosts: []string{"127.0.0.1:1"},
				Auth:  &options.Credential{AuthMechanism: "MONGODB-AWS"},
			},
			check: func(t *testing.T, err error) {
				require.ErrorIs(t, err, context.Canceled)
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(tc.ctx, 10*time.Second)
			defer cancel()
			storage, err := NewMongo(ctx, MongoConfig{
				DatabaseName:       "go-ipam",
				CollectionName:     "prefixes",
				MongoClientOptions: tc.clientOptions,
			})
			// `require.Nil` accepts typed nils; callers need a nil `Storage` interface.
			require.True(t, storage == nil)
			tc.check(t, err)
		})
	}

	t.Run("shared client options", func(t *testing.T) {
		originalTransport := http.DefaultTransport
		http.DefaultTransport = struct{ http.RoundTripper }{originalTransport}
		t.Cleanup(func() { http.DefaultTransport = originalTransport })
		httpClient := &http.Client{}
		opts := &options.ClientOptions{Hosts: []string{"127.0.0.1:1"}, HTTPClient: httpClient}
		for range 2 {
			t.Run("constructor", func(t *testing.T) {
				t.Parallel()
				storage, err := NewMongo(canceled, MongoConfig{MongoClientOptions: opts})
				require.True(t, storage == nil)
				require.ErrorIs(t, err, context.Canceled)
				require.Nil(t, opts.MaxPoolSize, "driver defaults must not modify caller-owned options")
				require.Same(t, httpClient, opts.HTTPClient)
			})
		}
	})

	t.Run("shared key vault options", func(t *testing.T) {
		keyVault := &options.ClientOptions{Hosts: []string{"127.0.0.1:1"}}
		opts := &options.ClientOptions{
			AutoEncryptionOptions: &options.AutoEncryptionOptions{
				KeyVaultClientOptions: keyVault,
				KeyVaultNamespace:     "keyvault.keys",
				KmsProviders:          map[string]map[string]any{"local": {"key": make([]byte, 96)}},
				// Fail after key-vault client construction, without loading encryption libraries.
				ExtraOptions: map[string]any{"cryptSharedLibPath": 42},
			},
		}
		for range 2 {
			t.Run("constructor", func(t *testing.T) {
				t.Parallel()
				storage, err := NewMongo(canceled, MongoConfig{MongoClientOptions: opts})
				require.True(t, storage == nil)
				require.ErrorContains(t, err, "cryptSharedLibPath")
				require.Nil(t, keyVault.MaxPoolSize, "nested driver defaults must not modify caller-owned options")
				require.Nil(t, keyVault.HTTPClient)
			})
		}
	})

	t.Run("server initialization", func(t *testing.T) {
		fixture := mongoStorageForTest(t)
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		prefixes, err := fixture.ReadAllPrefixes(ctx, "")
		require.NoError(t, err)
		require.Empty(t, prefixes)
		host, err := mdbContainer.Host(ctx)
		require.NoError(t, err)
		port, err := mdbContainer.MappedPort(ctx, "27017")
		require.NoError(t, err)
		cases := []struct {
			name            string
			password        string
			cancelAfterPing bool
			duplicateCIDRs  bool
			check           func(*testing.T, error)
		}{
			{
				name: "wrong SCRAM password", password: "wrong-password",
				check: func(t *testing.T, err error) {
					require.ErrorContains(t, err, "AuthenticationFailed")
				},
			},
			{
				name: "canceled after ping", password: "testuser", cancelAfterPing: true,
				check: func(t *testing.T, err error) {
					require.ErrorIs(t, err, context.Canceled)
				},
			},
			{
				name: "index rejected", password: "testuser", duplicateCIDRs: true,
				check: func(t *testing.T, err error) {
					require.True(t, mongo.IsDuplicateKeyError(err), "expected duplicate index error: %v", err)
				},
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
				defer cancel()
				collection := fixture.c.Database().Collection(bson.NewObjectID().Hex())
				t.Cleanup(func() {
					cleanup, done := context.WithTimeout(context.Background(), 10*time.Second)
					defer done()
					assert.NoError(t, collection.Drop(cleanup))
				})
				var seeded []prefixJSON
				if tc.duplicateCIDRs {
					prefix := Prefix{Cidr: "192.0.2.0/24", Namespace: "tenant", version: 7}
					duplicate := prefix
					duplicate.Namespace = "other-tenant"
					duplicate.version = 8
					seeded = []prefixJSON{prefix.toPrefixJSON(), duplicate.toPrefixJSON()}
					_, err := collection.InsertMany(ctx, seeded)
					require.NoError(t, err)
				}
				var poolsCreated, poolsClosed atomic.Int32
				var pingSucceeded, sessionsEnded atomic.Bool
				opts := options.Client().SetHosts([]string{net.JoinHostPort(host, port.Port())}).
					SetAuth(options.Credential{AuthMechanism: "SCRAM-SHA-1", Username: "testuser", Password: tc.password}).
					SetPoolMonitor(&event.PoolMonitor{Event: func(e *event.PoolEvent) {
						switch e.Type {
						case event.ConnectionPoolCreated:
							poolsCreated.Add(1)
						case event.ConnectionPoolClosed:
							poolsClosed.Add(1)
						}
					}}).
					SetMonitor(&event.CommandMonitor{
						Succeeded: func(_ context.Context, e *event.CommandSucceededEvent) {
							if e.CommandName == "endSessions" {
								sessionsEnded.Store(true)
							}
							if e.CommandName == "ping" {
								pingSucceeded.Store(true)
								if tc.cancelAfterPing {
									cancel()
								}
							}
						},
					})
				storage, err := NewMongo(ctx, MongoConfig{
					DatabaseName: collection.Database().Name(), CollectionName: collection.Name(), MongoClientOptions: opts,
				})
				tc.check(t, err)
				require.True(t, storage == nil)
				require.Equal(t, tc.password == "testuser", pingSucceeded.Load())
				verify, cancelVerify := context.WithTimeout(t.Context(), 10*time.Second)
				defer cancelVerify()
				names, err := fixture.c.Database().ListCollectionNames(verify, bson.M{"name": collection.Name()})
				require.NoError(t, err)
				if tc.duplicateCIDRs {
					require.Equal(t, []string{collection.Name()}, names)
					cursor, err := collection.Find(verify, bson.D{})
					require.NoError(t, err)
					var persisted []prefixJSON
					require.NoError(t, cursor.All(verify, &persisted))
					require.ElementsMatch(t, seeded, persisted, "failed initialization must preserve existing documents")
				} else {
					require.Empty(t, names, "failed initialization must not create the collection/index")
				}
				if tc.cancelAfterPing {
					require.True(t, sessionsEnded.Load(), "disconnect must finish session cleanup after caller cancellation")
				}
				require.Positive(t, poolsCreated.Load())
				require.Equal(t, poolsCreated.Load(), poolsClosed.Load(), "failed initialization must close every pool")
			})
		}
	})
}

func TestPrefix_toPrefixJSON(t *testing.T) {
	cases := []struct {
		name                   string
		childPrefixLength      int
		isParent               bool
		wantIsParent           bool
		availableChildPrefixes map[string]bool
	}{
		{
			name: "legacy child allocation", childPrefixLength: 26, wantIsParent: true,
			availableChildPrefixes: map[string]bool{"192.0.2.0/26": false, "192.0.2.64/26": true},
		},
		{
			name: "current parent", isParent: true, wantIsParent: true,
			availableChildPrefixes: map[string]bool{"192.0.2.0/26": false, "192.0.2.64/26": true},
		},
		{
			name: "current leaf", wantIsParent: false,
			availableChildPrefixes: map[string]bool{},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			want := Prefix{
				Cidr: "192.0.2.0/24", ParentCidr: "192.0.0.0/16", Namespace: "tenant",
				availableChildPrefixes: tc.availableChildPrefixes,
				childPrefixLength:      tc.childPrefixLength, isParent: tc.wantIsParent,
				ips: map[string]bool{"192.0.2.0": true, "192.0.2.255": true}, version: 7,
			}
			// A positive legacy childprefixlength sets parent state on reads.
			document := bson.M{
				"prefix":                 bson.M{"cidr": want.Cidr, "parentcidr": want.ParentCidr, "namespace": want.Namespace},
				"availablechildprefixes": want.availableChildPrefixes,
				"childprefixlength":      int32(tc.childPrefixLength), "isparent": tc.isParent,
				"ips": want.ips, "version": int64(7),
			}
			encoded, err := bson.Marshal(document)
			require.NoError(t, err)
			var stored prefixJSON
			require.NoError(t, bson.Unmarshal(encoded, &stored))
			require.Equal(t, want, stored.toPrefix())

			encoded, err = bson.Marshal(want.toPrefixJSON())
			require.NoError(t, err)
			var roundTrip prefixJSON
			require.NoError(t, bson.Unmarshal(encoded, &roundTrip))
			require.Equal(t, want, roundTrip.toPrefix())
			raw := bson.Raw(encoded)
			require.Equal(t, bson.TypeString, raw.Lookup("prefix", "cidr").Type)
			require.Equal(t, want.Cidr, raw.Lookup("prefix", "cidr").StringValue())
			require.Equal(t, bson.TypeInt64, raw.Lookup("version").Type)
			require.Equal(t, want.version, raw.Lookup("version").Int64())
			require.Equal(t, bson.TypeBoolean, raw.Lookup("isparent").Type)
			require.Equal(t, want.isParent, raw.Lookup("isparent").Boolean())
			require.Equal(t, bson.TypeInt32, raw.Lookup("childprefixlength").Type)
			require.Equal(t, bson.TypeEmbeddedDocument, raw.Lookup("availablechildprefixes").Type)
			require.Equal(t, bson.TypeEmbeddedDocument, raw.Lookup("ips").Type)
		})
	}
}

func TestMongodb_CreatePrefix(t *testing.T) {
	storage := mongoStorageForTest(t)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	prefix := Prefix{Cidr: "192.0.2.0/24"}
	_, err := storage.CreatePrefix(ctx, prefix, "")
	require.NoError(t, err)

	cases := []struct {
		name  string
		check func(*testing.T)
	}{
		{
			name: "API duplicate",
			check: func(t *testing.T) {
				_, err := storage.CreatePrefix(ctx, prefix, "")
				require.ErrorContains(t, err, "prefix already exists")
			},
		},
		{
			name: "unique index duplicate across namespaces and versions",
			check: func(t *testing.T) {
				duplicate := prefix
				duplicate.Namespace = "other-tenant"
				duplicate.version = 1
				_, err := storage.c.InsertOne(ctx, duplicate.toPrefixJSON())
				require.True(t, mongo.IsDuplicateKeyError(err), "duplicate prefix must be rejected by the unique index: %v", err)
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tc.check(t)
			persisted, err := storage.ReadPrefix(ctx, prefix.Cidr, "")
			require.NoError(t, err)
			require.Equal(t, prefix, persisted)
		})
	}
}

func TestMongodb_ReadPrefix(t *testing.T) {
	storage := mongoStorageForTest(t)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	canceled, cancelRead := context.WithCancel(ctx)
	cancelRead()
	cases := []struct {
		name    string
		ctx     context.Context
		wantErr error
	}{
		{name: "missing prefix", ctx: ctx, wantErr: mongo.ErrNoDocuments},
		{name: "canceled read", ctx: canceled, wantErr: context.Canceled},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := storage.ReadPrefix(tc.ctx, "192.0.2.0/24", "")
			require.ErrorIs(t, err, tc.wantErr)
		})
	}
}

func TestMongodb_DeletePrefix(t *testing.T) {
	storage := mongoStorageForTest(t)
	prefix := Prefix{
		Cidr: "192.0.2.0/24", ParentCidr: "192.0.0.0/16", Namespace: "tenant",
		ips: map[string]bool{"192.0.2.1": true}, version: 7,
	}
	cases := []struct {
		name     string
		existing bool
		wantErr  error
	}{
		{name: "missing prefix", wantErr: mongo.ErrNoDocuments},
		{name: "returns persisted document and removes it", existing: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			if tc.existing {
				_, err := storage.CreatePrefix(ctx, prefix, prefix.Namespace)
				require.NoError(t, err)
			}
			deleted, err := storage.DeletePrefix(ctx, Prefix{Cidr: prefix.Cidr}, prefix.Namespace)
			if tc.wantErr != nil {
				require.ErrorIs(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
			require.Equal(t, prefix, deleted)
			_, err = storage.ReadPrefix(ctx, prefix.Cidr, prefix.Namespace)
			require.ErrorIs(t, err, mongo.ErrNoDocuments)
		})
	}
}

func TestMongodb_UpdatePrefix(t *testing.T) {
	fixture := mongoStorageForTest(t)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	prefix := Prefix{Cidr: "192.0.2.0/24", ips: map[string]bool{"192.0.2.1": true}, version: 7}
	// Open a collection with an existing CIDR index and the predecessor BSON shape.
	_, err := fixture.c.InsertOne(ctx, bson.M{
		"prefix": bson.M{"cidr": prefix.Cidr, "parentcidr": "", "namespace": ""},
		"ips":    prefix.ips, "version": int64(7), "childprefixlength": int32(0), "isparent": false,
	})
	require.NoError(t, err)
	_, storage, err := startMongodb(fixture.c.Name())
	require.NoError(t, err)
	t.Cleanup(func() {
		cleanup, done := context.WithTimeout(context.Background(), 10*time.Second)
		defer done()
		assert.NoError(t, storage.c.Database().Client().Disconnect(cleanup))
	})
	persisted, err := storage.ReadPrefix(ctx, prefix.Cidr, "")
	require.NoError(t, err)
	require.Equal(t, prefix, persisted)
	updated, err := storage.UpdatePrefix(ctx, prefix, "")
	require.NoError(t, err)
	require.Equal(t, int64(8), updated.version)

	canceled, cancelUpdate := context.WithCancel(ctx)
	cancelUpdate()
	cases := []struct {
		name    string
		ctx     context.Context
		prefix  Prefix
		wantErr error
	}{
		{name: "stale version", ctx: ctx, prefix: prefix, wantErr: ErrOptimisticLockError},
		{name: "canceled update", ctx: canceled, prefix: updated, wantErr: context.Canceled},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tc.prefix.ips = map[string]bool{"192.0.2.2": true}
			_, err := storage.UpdatePrefix(tc.ctx, tc.prefix, "")
			require.ErrorIs(t, err, tc.wantErr)
			if tc.wantErr == context.Canceled {
				require.NotErrorIs(t, err, ErrOptimisticLockError, "cancellation must not trigger an optimistic-lock retry")
			}
			persisted, err := storage.ReadPrefix(ctx, prefix.Cidr, "")
			require.NoError(t, err)
			require.Equal(t, updated, persisted)
		})
	}
}

func mongoStorageForTest(t *testing.T) *mongodb {
	t.Helper()
	if backend != "" && backend != "MongoDB" {
		t.Skip("MongoDB backend not selected")
	}
	_, storage, err := startMongodb(bson.NewObjectID().Hex())
	require.NoError(t, err)
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		assert.NoError(t, storage.c.Drop(ctx))
		assert.NoError(t, storage.c.Database().Client().Disconnect(ctx))
	})
	return storage
}
