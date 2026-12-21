# NICo REST Installation Guide

## Overview

This is a **prescriptive, BYO-Kubernetes bring-up guide** for the NICo REST cloud components. It encodes the **order of operations**, the **exact manifest paths** from this repository, and what you must configure for your environment.

> The software is provided "as is" without warranties of any kind. Features,
> APIs, and configurations may change in future releases. For production
> deployments, please test thoroughly in non-critical environments first.

### Deployment topology

NICo REST can be deployed in two ways:

- **Co-located:** The REST layer and Core services run together in the same datacenter cluster.
- **Cloud-hosted:** The REST layer runs anywhere (cloud, remote DC) and Site Agents running at each datacenter connect back to it. Multiple NVIDIA Infrastructure Controller Core instances in different datacenters can each connect through their own Site Agent.

This guide covers the cloud-hosted topology — deploying the REST control plane components on a Kubernetes cluster that site agents will connect to from remote sites.

All manifests live under `deploy/kustomize/` with the following structure:

```text
deploy/kustomize/
├── base/                 # Reusable base manifests (not applied directly)
│   ├── api/              # nico-rest-api
│   ├── cert-manager/     # nico-rest-cert-manager (internal PKI service)
│   ├── cert-manager-io/  # cert-manager.io ClusterIssuer
│   ├── common/           # Shared secrets and certs (nico-rest namespace)
│   ├── db/               # Database migration job
│   ├── keycloak/         # Keycloak identity provider
│   ├── mock-core/        # nico-rest-mock-core (dev/test only)
│   ├── postgres/         # PostgreSQL database
│   ├── site-agent/       # nico-rest-site-agent
│   ├── site-manager/     # nico-rest-site-manager + Site CRD
│   ├── temporal-helm/    # Temporal TLS certs and namespace resources
│   └── workflow/         # nico-rest-cloud-worker + nico-rest-site-worker
└── overlays/             # Environment-specific overlays (sets image registry/tag)
    ├── api/
    ├── cert-manager/
    ├── db/
    ├── mock-core/
    ├── site-agent/
    ├── site-manager/
    └── workflow/
```

**Namespaces used:**

| Namespace | Contents |
|---|---|
| `nico-rest` | All NICo REST workloads |
| `postgres` | PostgreSQL |
| `temporal` | Temporal workflow engine |

---

## Prerequisites

- Kubernetes cluster (v1.27+)
- `kubectl` configured with cluster-admin access
- `helm` (v3) — for the vendored Temporal chart at `temporal-helm/temporal/`
- [cert-manager](https://cert-manager.io/docs/installation/) installed in the cluster (v1.13+)
- Container images built and pushed to a registry accessible from the cluster — see [Building and Pushing Images](#building-and-pushing-images)

---

## Order of Operations

```text
1.  Create namespaces
2.  Create CA signing secret            ← prerequisite for nico-rest-cert-manager
3.  Deploy PostgreSQL
4.  Deploy Keycloak                     ← depends on PostgreSQL
5.  Deploy nico-rest-cert-manager    ← depends on CA signing secret
6.  Apply cert-manager.io ClusterIssuer ← depends on nico-rest-cert-manager
7.  Apply common secrets & certs        ← depends on ClusterIssuer
8.  Deploy Temporal                     ← depends on Temporal TLS certs
9.  Run DB migrations                   ← depends on PostgreSQL
10. Deploy nico-rest-site-manager    ← depends on ClusterIssuer, Site CRD
11. Deploy nico-rest-api             ← depends on all of the above
12. Deploy nico-rest-workflow        ← depends on all of the above
13. Deploy nico-rest-site-agent      ← depends on all of the above
```

---

## Step 1 — Create Namespaces

```bash
kubectl create namespace nico-rest
kubectl apply -f deploy/kustomize/base/postgres/namespace.yaml
kubectl apply -f deploy/kustomize/base/temporal-helm/namespace.yaml
```

**Files:**

- `deploy/kustomize/base/postgres/namespace.yaml` — creates `postgres` namespace
- `deploy/kustomize/base/temporal-helm/namespace.yaml` — creates `temporal` namespace

---

## Step 2 — Create the CA Signing Secret

### What it is

Before we begin with the installation, we need a root CA (certificate + private key) provided as a Kubernetes Secret named `ca-signing-secret` in the `nico-rest` namespace.

The cert-manager.io `ClusterIssuer` references this secret to issue certificates for all other components. It is also used by `nico-rest-cert-manager`, which is the internal PKI service for NICo REST working in conjunction with cert-manager.io to dynamically dispense mTLS certificate for all connecting Site Agents.

The CA certificate is the trust anchor for the entire deployment. Every TLS certificate issued to NICo REST workloads — `site-manager` HTTPS cert, `site-agent` gRPC/Temporal client certs — traces back to this CA.

### Required secret shape

```text
Secret name: ca-signing-secret  (type: kubernetes.io/tls)
Namespaces:  `nico-rest`  and  `cert-manager`
Keys:
  tls.crt  →  PEM-encoded root CA certificate
  tls.key  →  PEM-encoded root CA private key
```

The secret must exist in both `nico-rest` (for `nico-rest-cert-manager`) and `cert-manager` (for the cert-manager.io `ClusterIssuer`).

### Option A — Use the helper script (recommended)

A `gen-site-ca.sh` script is provided at `scripts/gen-site-ca.sh`. It generates a self-signed RSA 4096 root CA and creates `ca-signing-secret` in both namespaces in one step:

```bash
# Apply directly to the cluster
./scripts/gen-site-ca.sh

# Apply to a non-default namespace
./scripts/gen-site-ca.sh --namespace my-nico-ns

# Write cert files to disk without running kubectl (apply manually later)
./scripts/gen-site-ca.sh --output-dir /tmp/nico-ca

# See all options
./scripts/gen-site-ca.sh --help
```

The script creates a CA with proper `v3_ca` extensions (basicConstraints, keyUsage) and applies it to both namespaces using `kubectl create secret tls --dry-run=client | kubectl apply`.

### Option B — Bring your own CA

If you have an existing PKI (HSM, enterprise CA, etc.), create the secret directly from your PEM files:

```bash
kubectl create secret tls ca-signing-secret \
  --cert=/path/to/ca.crt \
  --key=/path/to/ca.key \
  -n nico-rest --dry-run=client -o yaml | kubectl apply -f -

kubectl create secret tls ca-signing-secret \
  --cert=/path/to/ca.crt \
  --key=/path/to/ca.key \
  -n cert-manager --dry-run=client -o yaml | kubectl apply -f -
```

---

## Step 3 — Deploy PostgreSQL

### What it is

A single-replica PostgreSQL 14 StatefulSet that hosts all databases for the NICo REST stack. This is provided as a **reference deployment** — if you already operate a PostgreSQL instance, skip this step entirely and go straight to Step 9 (DB migrations). You will need to manually create the databases and users listed below on your existing instance before running migrations.

### Manifests

| File | Contents |
|---|---|
| `base/postgres/namespace.yaml` | `postgres` namespace |
| `base/postgres/admin-creds.yaml` | Secret `admin-creds` — postgres superuser password |
| `base/postgres/init-configmap.yaml` | ConfigMap `postgres-init` — SQL init script |
| `base/postgres/statefulset.yaml` | StatefulSet `postgres` — `postgres:14.4-alpine`, 10Gi PVC |
| `base/postgres/service.yaml` | ClusterIP Service on port 5432 — DNS: `postgres.postgres` |
| `base/postgres/adminer.yaml` | Optional Adminer web UI |

### Databases created at init time

| Database | User | Used by |
|---|---|---|
| `nico` | `nico` | nico-rest-api, workflow workers |
| `keycloak` | `keycloak` | Keycloak |
| `temporal` | `temporal` | Temporal |
| `temporal_visibility` | `temporal` | Temporal |

### Credentials to change for production

- `base/postgres/admin-creds.yaml` — change `password: "postgres"` to a strong password
- Per-database passwords are embedded in `init-configmap.yaml` and must be kept in sync with `base/common/db-creds.yaml` and `base/temporal-helm/db-creds.yaml`

### Apply

```bash
kubectl apply -k deploy/kustomize/base/postgres
kubectl rollout status statefulset/postgres -n postgres
```

---

## Step 4 — Deploy Keycloak

### What it is

Keycloak is the **reference OIDC identity provider** for the NICo REST API. It handles authentication and issues JWTs that the API validates on every request. It is pre-loaded with the `nico-dev` realm via an imported realm ConfigMap, which includes the `nico-api` client, realm roles, and a set of pre-seeded dev users.

Users of NICo can also bring their own OpenID/OAuth JWT Provider, see [Auth docs](https://github.com/dsx-ai-factory/infra-controller/tree/main/rest-api/auth) for more details.

### Manifests

| File | Contents |
|---|---|
| `base/keycloak/deployment.yaml` | Deployment `keycloak` — `quay.io/keycloak/keycloak:26.8.3` |
| `base/keycloak/realm-configmap.yaml` | ConfigMap `keycloak-realm` — `nico-dev` realm JSON |
| `base/keycloak/service.yaml` | ClusterIP Service on port 8082 — DNS: `keycloak.nico-rest` |

### Pre-configured realm

The `nico-dev` realm includes:

- **Client:** `nico-api` with client secret `nico-local-secret`
- **Realm roles:** `admin`, `user`, `test-org:PROVIDER_ADMIN`, `test-org:TENANT_ADMIN`, `test-org:PROVIDER_VIEWER`
- **Pre-seeded dev users:**

  | Username | Password | Roles |
  |---|---|---|
  | `testuser` | `testpassword` | `user`, `test-org:TENANT_ADMIN` |
  | `admin` | `adminpassword` | `admin`, `user`, `test-org:PROVIDER_ADMIN`, `test-org:TENANT_ADMIN` |
  | `provider` | `providerpassword` | `user`, `test-org:PROVIDER_ADMIN` |

### Configuration to change for production

- Replace `start-dev` in `deployment.yaml` args with `start` and configure proper TLS. The [management interface](https://www.keycloak.org/server/management-interface) on port `9000` inherits the server's TLS settings, so set `scheme: HTTPS` on the probes as well
- Remove or change the pre-seeded user passwords
- Update the `keycloak-client-secret` in `base/common/keycloak-client-secret.yaml` — must match the `secret` field in the realm JSON

### Apply

On a cluster whose `keycloak` database holds a realm created on Keycloak `24.0`, the command below starts `26.8.3`, which migrates that database one way. Before running it:

- Dump the `keycloak` database. Keycloak does not support `24.0` on a migrated database, so the dump is the only way back.
- Record the `kc.org.domain` of each identity provider in the realm, then set it again after the rollout. The upgrade removes that entry, so email login fails without it. [Identity Providers](../../docs/manuals/upgrade.md#identity-providers) has both commands. Pass `-r nico-dev` in place of `-r nico`.

A new deployment needs neither step.

The client scope script below and the admin login in [Opening an Admin Session](../../docs/configuration/tenant-management-keycloak.md#opening-an-admin-session) reach Keycloak at `http://localhost:8080` inside the pod, which a Keycloak that serves only HTTPS refuses:

- To export and restore identity provider domains over HTTPS, pass a Keycloak HTTPS URL that the pod can reach to `kcadm.sh config credentials --server` instead of `http://localhost:8080` and configure `kcadm.sh` to trust the server certificate. Sign in before exporting on `24.0`, then sign in again in the replacement pod before restoring on `26.8.3`.
- To assign client scopes without HTTP, open each client's **Client scopes** tab in the Admin Console instead of running the script below: assign `service_account` as a default scope on every client with service accounts enabled, then `kc-admin-api` as an optional scope on `nico-api`.

```bash
kubectl apply -k deploy/kustomize/base/keycloak -n nico-rest
```

`--import-realm` skips a realm that already exists. If the `keycloak` database holds a `nico-dev` realm created on Keycloak `24.0`, assign the client scopes that `26.8.3` reads once the rollout finishes. Run this in a Bash shell from `rest-api/`. The `script=` and `test` lines stop the command when the script cannot be read. Without them, the pod runs an empty command, which succeeds:

```bash
kubectl rollout status deployment/keycloak -n nico-rest &&
  script=$(cat ../helm-prereqs/keycloak/reconcile-client-scopes.sh) &&
  test -n "$script" &&
  kubectl exec -n nico-rest deployment/keycloak -- \
    bash -c "$script" reconcile-client-scopes nico-dev nico-api
```

Without this step, the Keycloak Admin API answers `nico-rest-api` with `401`. Keycloak also leaves the `client_id` claim out of the token of a service account client that requested no token before the upgrade. A `nico-dev` realm that `26.8.3` imports from `base/keycloak/realm-configmap.yaml` needs no extra step.

A realm file of your own must list the client scopes that file lists, because a client that sets `defaultClientScopes` gets only those. The script does not assign `basic`. A token without it has no `sub` claim, so `nico-rest-api` answers `401`. [A Realm File of Your Own](../../docs/manuals/upgrade.md#a-realm-file-of-your-own) says which client needs which scope.

The script logs in with `KC_BOOTSTRAP_ADMIN_PASSWORD` from the pod. If the `master` admin password no longer matches that value, the script fails at login and assigns no scope. In that case, send the current password on stdin from a file that only your user can read:

```bash
script=$(cat ../helm-prereqs/keycloak/reconcile-client-scopes.sh) &&
  test -n "$script" &&
  kubectl exec -i -n nico-rest deployment/keycloak -- \
    bash -c "$script" reconcile-client-scopes nico-dev nico-api \
    --password-stdin < /path/to/keycloak-admin-password
```

Add `--admin-user <name>` before `--password-stdin` when the admin user is not the one in the Deployment.

---

## Step 5 — Deploy `nico-rest-cert-manager`

### What it is

`nico-rest-cert-manager` is the internal PKI microservice (also referred as `credsmgr`). It uses native Go PKI to vend mTLS certificates for components over HTTPS, primarily for dynamic/external entities e.g. Site Agents. When the `site-manager` receives a new site registration, it calls `nico-rest-cert-manager` service to issue the client certificates `site-agent` will use to authenticate. It exposes two ports:

- **8000** (HTTPS) — authenticated certificate issuance API; see [Certificate issuance authentication](#certificate-issuance-authentication)
- **8001** (HTTP) — health and liveness endpoint

### Manifests

| File | Contents |
|---|---|
| `base/cert-manager/deployment.yaml` | Deployment `nico-rest-cert-manager` — mounts `ca-signing-secret` |
| `base/cert-manager/service.yaml` | ClusterIP Service — ports 8000 (https) and 8001 (http) |
| `base/cert-manager/rbac.yaml` | ServiceAccount with API token mounting disabled; no Kubernetes API permissions |

The `nico-rest-cert-manager` Helm chart also sets `GOMEMLIMIT` on this Deployment, which the Kustomize base does not. Refer to [GOMEMLIMIT Defaults in the Helm Charts](#gomemlimit-defaults-in-the-helm-charts).

### CLI flags (set in `deployment.yaml`)

| Flag | Default | Description |
|---|---|---|
| `--ca-cert-file` | `/etc/pki/ca/tls.crt` | Path to CA cert (from `ca-signing-secret`) |
| `--ca-key-file` | `/etc/pki/ca/tls.key` | Path to CA key (from `ca-signing-secret`) |
| `--ca-common-name` | `NICo Local Dev CA` | CN stamped on the CA |
| `--ca-organization` | `NVIDIA` | Organization stamped on the CA |
| `--tls-port` | `8000` | HTTPS listen port |
| `--insecure-port` | `8001` | HTTP health port |
| `--ca-base-dns` | `nico.local` | DNS suffix used in issued certs |
| `--dns-name` | the Service's four in-cluster names plus `localhost` | SAN stamped on the HTTPS listener's own certificate |

`--dns-name` is repeatable, and the first value supplied replaces the built-in
default (`credsmgr.csm` and `localhost`, the latter matching site-manager's own
default `--creds-manager-url`) rather than adding to it. Every hostname a client
dials over port 8000 has to be listed, because TLS hostname verification
consults only the certificate's SANs. The manifests pass
`nico-rest-cert-manager`, `nico-rest-cert-manager.nico-rest`,
`nico-rest-cert-manager.nico-rest.svc`,
`nico-rest-cert-manager.nico-rest.svc.cluster.local`, and `localhost`. Deploying
into a namespace other than `nico-rest` requires updating these names and Site
Manager's `--creds-manager-url` in `base/site-manager/deployment.yaml` together.
A client dialing a hostname absent from the SANs fails TLS hostname verification.

### Apply

Using the overlay (sets image registry and tag):

```bash
# Edit deploy/kustomize/overlays/cert-manager/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/cert-manager | kubectl apply -f -
```

```bash
kubectl rollout status deployment/nico-rest-cert-manager -n nico-rest
```

---

## Step 6 — Apply cert-manager.io ClusterIssuer

### What it is

A cert-manager.io `ClusterIssuer` named `nico-rest-ca-issuer` that uses `ca-signing-secret` to sign certificates cluster-wide. All `Certificate` resources created by subsequent steps reference this issuer — Temporal TLS certs, site-manager TLS, site-agent gRPC certs, and Temporal client certs all flow through it. The ClusterIssuer is used for generating mTLS certs for static/well known in cluster services.

### Manifests

| File | Contents |
|---|---|
| `base/cert-manager-io/cluster-issuer.yaml` | `ClusterIssuer` `nico-rest-ca-issuer` — references `ca-signing-secret` |

> **Note:** cert-manager.io reads the CA secret for a `ClusterIssuer` from the `cert-manager` controller namespace. The helper script in Step 2 (`gen-site-ca.sh`) creates `ca-signing-secret` in both `nico-rest` and `cert-manager` automatically. If you created the secret manually, ensure it exists in both namespaces before applying this step.

### Apply

```bash
kubectl apply -k deploy/kustomize/base/cert-manager-io
kubectl get clusterissuer nico-rest-ca-issuer
# READY column should show True
```

---

## Step 7 — Apply Common Secrets and Certificates

### What it is

The `common/` base provides all shared secrets and cert-manager `Certificate` resources consumed by `nico-rest-api` and the workflow workers in the `nico-rest` namespace. These must exist before those workloads are deployed.

### Manifests

| File | Secret name | Contents |
|---|---|---|
| `base/common/db-creds.yaml` | `db-creds` | `password: nico` — DB password for the `nico` user |
| `base/common/keycloak-client-secret.yaml` | `keycloak-client-secret` | `keycloak-client-secret: nico-local-secret` — Keycloak OIDC client secret |
| `base/common/temporal-encryption-key.yaml` | `temporal-encryption-key` | `temporal-encryption-key: local-dev` — Temporal payload encryption key |
| `base/common/image-pull-secret.yaml` | `image-pull-secret` | Docker registry credentials — placeholder for public/open images, replace for private registries |
| `base/common/temporal-client-cloud-cert.yaml` | `temporal-client-cloud-certs` | cert-manager `Certificate` — TLS client cert for Temporal, used by API and workflow workers |

### `temporal-client-cloud-cert` Certificate

This cert-manager `Certificate` is issued by `nico-rest-ca-issuer` and stored in the secret `temporal-client-cloud-certs`. It covers the following DNS names, allowing the API and both workers to authenticate to Temporal as the same logical client identity:

```text
temporal-client, nico-rest-api, cloud-worker, site-worker
```

Duration: 90 days, auto-renewed 15 days before expiry.

### Values to change for production

| Secret | Key | Change to |
|---|---|---|
| `db-creds` | `password` | Real `nico` DB password |
| `keycloak-client-secret` | `keycloak-client-secret` | Real Keycloak client secret (must match the value in the realm JSON) |
| `temporal-encryption-key` | `temporal-encryption-key` | A randomly generated 32+ byte key — **must be the same across API and all workers** |
| `image-pull-secret` | `.dockerconfigjson` | Base64-encoded Docker config for your container registry |

### Apply

```bash
kubectl apply -k deploy/kustomize/base/common
```

---

## Step 8 — Deploy Temporal

### What it is

Temporal is the durable workflow engine that coordinates all async and long-running operations in NICo REST. The `cloud-worker` and `site-worker` services connect to it to poll and execute workflow tasks. `nico-rest-api` schedules temporal workflows for `cloud-worker` and `site-agent` to execute. Temporal itself is deployed via the Helm chart vendored at `temporal-helm/temporal/`.

### Versions used

| Component | Image | Version |
|---|---|---|
| Temporal server | `temporalio/server` | `1.26.2` |
| Admin tools | `temporalio/admin-tools` | `1.26.2` |
| Temporal UI | `temporalio/ui` | `2.26.2` |

Helm chart version: `0.35.0` (appVersion `1.22.6` in Chart.yaml — the image tags in `values-kind.yaml` override this to `1.26.2`)

### Prerequisites in the cluster before installing Temporal

The following resources must exist in the `temporal` namespace before the Helm chart is installed, because the chart mounts them as volumes:

```bash
# Apply Temporal namespace, db-creds Secret, and TLS Certificate resources
kubectl apply -k deploy/kustomize/base/temporal-helm
```

Wait for cert-manager to issue all three certificate secrets:

```bash
kubectl get secret server-interservice-certs server-cloud-certs server-site-certs -n temporal
```

### TLS certificates applied by `base/temporal-helm/certificates.yaml`

Three `Certificate` resources are created in the `temporal` namespace by cert-manager, all issued by `nico-rest-ca-issuer`:

| Certificate | Secret | Purpose |
|---|---|---|
| `server-interservice-cert` | `server-interservice-certs` | mTLS for Temporal internode communication (frontend ↔ history ↔ matching ↔ worker) |
| `server-cloud-cert` | `server-cloud-certs` | TLS endpoint for `cloud` namespace clients — DNS: `cloud.temporal-frontend.*` |
| `server-site-cert` | `server-site-certs` | TLS endpoint for `site` namespace clients — DNS: `site.temporal-frontend.*` |

These secrets are mounted into the Temporal server pods by the Helm values.

### Helm install

The Helm chart and our values files are vendored in the repository:

```bash
helm install temporal temporal-helm/temporal \
  --namespace temporal \
  --values temporal-helm/temporal/values-kind.yaml
```

`values-kind.yaml` is the reference values file for a local/kind cluster. It configures:

- PostgreSQL persistence (`postgres.postgres.svc.cluster.local`, databases `temporal` and `temporal_visibility`)
- mTLS on all internode and frontend communication using the cert secrets above
- Frontend host overrides for `cloud.server.temporal.local` and `site.server.temporal.local` so that the cloud and site client namespaces use their dedicated server certificates
- Schema setup and update jobs enabled (`schema.setup.enabled: true`, `schema.update.enabled: true`)
- `worker.historyScannerDataMinAge: 72h` dynamic config, so history without a workflow is deleted after `72h` instead of `60` days
- `worker.batcherRPS: 20` dynamic config for the `site` namespace, so the hourly cleanup of successful inventory workflows deletes up to `20` per second instead of `50`

For a production deployment, copy `values-kind.yaml` and adjust resource limits, replica counts, and any environment-specific settings.

### Create Temporal namespaces

After Temporal is running, create the `cloud` and `site` namespaces that the workflow workers register to:

The `temporal-admintools` pod has the TLS environment variables pre-configured via the Helm values, so no TLS flags are needed on the CLI commands themselves. You do need to pass `--address` since the pod's default is `localhost:7233`:

```bash
kubectl exec -it -n temporal deployment/temporal-admintools -- \
  temporal operator namespace create cloud \
  --address temporal-frontend.temporal:7233

kubectl exec -it -n temporal deployment/temporal-admintools -- \
  temporal operator namespace create site \
  --address temporal-frontend.temporal:7233
```

---

## Step 9 — Run Database Migrations

### What it is

A Kubernetes `Job` that runs the NICo REST database schema migrations against the `nico` PostgreSQL database. It uses an init container to wait for PostgreSQL to be ready before running, and will retry up to 30 times to handle cases where PostgreSQL is still starting.

### Manifests

| File | Contents |
|---|---|
| `base/db/job.yaml` | Job `nico-rest-db-migration` — init container waits for `postgres.postgres:5432`, then runs migrations using the `nico-rest-db` image |

### Configuration

| Env var | Value | Source |
|---|---|---|
| `PGHOST` | `postgres.postgres` | Manifest |
| `PGPORT` | `5432` | Manifest |
| `PGDATABASE` | `nico` | Manifest |
| `PGUSER` | `nico` | Manifest |
| `PGPASSWORD` | From Secret | `db-creds` → `password` |

### Apply

```bash
# Edit deploy/kustomize/overlays/db/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/db | kubectl apply -f -

kubectl wait --for=condition=complete job/nico-rest-db-migration -n nico-rest --timeout=120s
```

---

## Step 10 — Deploy `nico-rest-site-manager`

### What it is

`nico-rest-site-manager` manages the full lifecycle of remote sites. It is the control-plane component that:

- Exposes an HTTPS API on port **8100** that site agents call during bootstrap to obtain their Temporal client certificates and registration credentials.
- Creates and manages `Site` custom resources in the `nico-rest` namespace, one per registered site.
- Calls `nico-rest-cert-manager` to issue certificates for newly registering sites.
- Tracks each site's bootstrap state (`AwaitHandshake` → `HandshakeComplete` → `RegistrationComplete`).

### Manifests

| File | Contents |
|---|---|
| `base/site-manager/site-crd.yaml` | CRD `sites.forge.nvidia.io` — the `Site` custom resource |
| `base/site-manager/deployment.yaml` | Deployment `nico-rest-site-manager` |
| `base/site-manager/client-certificate.yaml` | Separate client-only SPIFFE certificate for issuance admission |
| `base/site-manager/certificate.yaml` | cert-manager `Certificate` `site-manager-tls` — TLS cert for the HTTPS server |
| `base/site-manager/rbac.yaml` | ServiceAccount + Role/RoleBinding + ClusterRole/ClusterRoleBinding |
| `base/site-manager/service.yaml` | ClusterIP Service on port 8100 — DNS: `nico-rest-site-manager.nico-rest` |

The `nico-rest-site-manager` Helm chart also sets `GOMEMLIMIT` on this Deployment, which the Kustomize base does not. Refer to [GOMEMLIMIT Defaults in the Helm Charts](#gomemlimit-defaults-in-the-helm-charts).

### Site CRD (`sites.forge.nvidia.io`)

```yaml
spec:
  uuid:       # Unique site identifier (UUID)
  sitename:   # Human-readable site name
  provider:   # Infrastructure provider name
  fcorg:      # Organization identifier
status:
  bootstrapstate:     # AwaitHandshake | HandshakeComplete | RegistrationComplete
  controlplanestatus: # Status string
  otp:
    passcode:   # One-time passcode for site-agent bootstrap
    timestamp:  # OTP expiry
```

### CLI flags (set in `deployment.yaml`)

| Flag | Value | Description |
|---|---|---|
| `--listen-port` | `8100` | HTTPS listen port |
| `--creds-manager-url` | `https://nico-rest-cert-manager.nico-rest:8000` | URL to nico-rest-cert-manager; the hostname must be one of that service's `--dns-name` SANs |
| `--creds-manager-ca-path` | `/etc/credsmgr-ca/ca.crt` | CA bundle verifying nico-rest-cert-manager (`tls.crt` from `ca-signing-secret`) |
| `--tls-cert-path` | `/etc/tls/tls.crt` | TLS cert path (from `site-manager-tls` secret) |
| `--tls-key-path` | `/etc/tls/tls.key` | TLS key path (from `site-manager-tls` secret) |
| `--namespace` | Pod namespace | Kubernetes namespace to watch for Site CRs |

Connections to nico-rest-cert-manager are verified, so `--creds-manager-ca-path`
must point at a readable PEM bundle containing the CA that signed that service's
listener. Site Manager exits at startup if the file is missing or holds no
certificates, rather than falling back to an unverified connection.

That bundle is `ca-signing-secret`, the CA nico-rest-cert-manager signs with,
projected into the pod at `/etc/credsmgr-ca/ca.crt`. Helm selects the Secret with
`nico-rest-site-manager.credsManagerCa.secretName`. Only `tls.crt` is mounted,
so the signing key stays in the secret. Note that this is deliberately not the
issuer of Site Manager's own `site-manager-tls` certificate: the two are
configured independently, and pointing `site-manager-tls` at a different issuer
would otherwise leave Site Manager trusting a CA that never signed the listener
it is verifying.

#### Rotating `ca-signing-secret`

Both services read this CA once at startup: nico-rest-cert-manager loads the
signing key and certificate when it builds its issuer, and Site Manager builds
its trust pool when it constructs the client. Neither notices the projected file
changing underneath it, so replacing `ca-signing-secret` takes effect only when
the pods restart.

While the secret holds a single CA, no restart order avoids an outage, because
whichever side restarts first disagrees with the other: restart
nico-rest-cert-manager and it signs with the new CA while Site Manager still
trusts only the old one; restart Site Manager and it trusts only the new CA
while the listener is still signed by the old one. Either way `/v1/sitecreds`
fails with `x509: certificate signed by unknown authority` until both have
restarted.

To rotate without an outage, have the secret hold both CAs for the duration, so
that there is a state Site Manager can restart into that trusts the listener
both before and after the issuer moves:

```bash
# tls.crt carries the new CA followed by the old one, so Site Manager trusts
# both, while tls.key is the new CA's key, so the listener is signed by the new.
# The new CA has to come first: kubectl checks tls.key against the leading
# certificate and rejects the secret outright if the old one is first.
cat new-ca.crt old-ca.crt > bundle.crt

# Both namespaces, as in Step 2: nico-rest feeds the two deployments and
# cert-manager feeds the nico-rest-ca-issuer ClusterIssuer.
for ns in nico-rest cert-manager; do
  kubectl create secret tls ca-signing-secret \
    --cert=bundle.crt --key=new-ca.key \
    -n "$ns" --dry-run=client -o yaml | kubectl apply -f -
done

# Site Manager first, and let it finish. It is the side whose trust widens to
# cover both CAs, so until it has restarted it still trusts only the old one.
# Restarting the issuer first would move the listener to a CA Site Manager does
# not yet know, which is the outage this procedure exists to avoid.
kubectl rollout restart deployment/nico-rest-site-manager -n nico-rest
kubectl rollout status deployment/nico-rest-site-manager -n nico-rest

kubectl rollout restart deployment/nico-rest-cert-manager -n nico-rest
kubectl rollout status deployment/nico-rest-cert-manager -n nico-rest
```

nico-rest-cert-manager signs with the first certificate in `tls.crt`, so it
picks up the new CA and ignores the trailing old one. `/v1/pki/ca/pem` serves
the file verbatim, so it returns both certificates while the bundle is in place,
whereas `/v1/pki/ca` decodes it and returns only the leading one.

Before removing the old CA, explicitly renew Site Manager's client
`Certificate`, `site-manager-client-tls` by default, and verify that its replacement
chains to the new client CA. Updating the issuer's CA Secret alone does not
trigger cert-manager.io to reissue existing certificates. Allow the new Secret
to reach Site Manager and its client certificate to reload before proceeding;
otherwise `ENFORCE` rejects the old client certificate with HTTP 401.

Replace or wait out every certificate that still depends on the old CA,
including the 2160-hour client certificate. Then re-apply the Secret with
`new-ca.crt` alone and restart both deployments in the same order to drop old CA
trust. A dedicated client CA has its own rotation: overlap its trust bundle in
REST Cert Manager, restart it, renew the client certificate, and remove the
old client CA only after the replacement is in use.

### Certificate issuance authentication

REST Cert Manager (`nico-rest-cert-manager`) checks the client certificate and
exact SPIFFE URI of callers to `POST /v1/pki/cloud-cert`. Its mode determines
whether a failed check blocks issuance:

- `ENFORCE`, the Helm and Kustomize default, returns HTTP 401 for missing or
  invalid client credentials and HTTP 403 for a trusted certificate whose URI
  is outside the allowlist.
- `AUDIT`, the binary default, logs callers it would reject but still issues
  their certificates. It supports mixed-version upgrades but **does not protect
  the endpoint**. Upgrading from a release that predates client authentication
  goes through it; see [Turn on enforcement](#turn-on-enforcement).

The CA endpoints (`/v1/pki/ca` and `/v1/pki/ca/pem`) and health checks do not
require a client certificate. Both modes apply the certificate lifetime bounds
below.

Site Manager uses a separate client-only certificate in `site-manager-client-tls`,
created by the Helm chart or `base/site-manager/client-certificate.yaml`.
cert-manager.io issues it for 90 days and renews it 15 days before expiry.
Site Manager polls the mounted certificate and key every 30 seconds; Kubernetes
Secret projection adds delay, and new TLS connections use the replacement.
CA trust changes still require a restart.

#### Turn on enforcement

A fresh install needs none of this. It starts in `ENFORCE`, and the same
release issues Site Manager's client certificate and allowlists the identity
it carries, so there is no earlier state to verify against.

Upgrading a release that predates client authentication does need `AUDIT` in
between. The two deployments roll without ordering guarantees, and a Site
Manager that has not restarted yet presents no client certificate at all.

1. Upgrade with authorization held in `AUDIT`: `CERT_AUTH_MODE=AUDIT`, or
   Helm's `nico-rest-cert-manager.authorization.mode: AUDIT`. Wait for the
   client certificate and both deployments to become ready. For an externally
   managed client certificate, provision its Secret before upgrading.
2. Complete a Site Agent credential handshake using a valid, unexpired OTP
   (`POST /v1/sitecreds`). Creating or registering a Site alone does not request
   a certificate. Inspect issuance logs from every REST Cert Manager replica
   over a window that includes this handshake; for the default namespace:

   ```bash
   kubectl -n nico-rest logs -l app=nico-rest-cert-manager --since=1h --tail=-1 \
     | grep 'certificate issuance'
   ```

   Adjust the namespace and time window to your deployment. Require an
   `authorized caller` entry with Site Manager's configured `service_identity`;
   no matching log lines is not evidence of success. Investigate every
   `rejected caller` entry and any unexpected authorized identity before continuing.
3. Drop the `AUDIT` override to return to the `ENFORCE` default, and roll out
   REST Cert Manager again. Enforcing during the initial upgrade rejects older
   Site Manager pods and can interrupt Site Agent handshakes.

Before rolling back to a release without client authentication, return to
`AUDIT` and wait for REST Cert Manager's rollout. This avoids rejecting older
Site Manager pods during a mixed-version or partial rollback.

#### Settings

CLI flags take precedence over environment variables, then binary defaults.
Helm and Kustomize set the new authentication settings through environment
variables so older images can ignore them. Helm rejects reserved authentication
keys in `extraEnv`; use the dedicated values instead.

| Environment variable (CLI flag) | Helm value | Default and behavior |
|---|---|---|
| `CERT_AUTH_MODE` (`--authorization-mode`) | `nico-rest-cert-manager.authorization.mode` | `ENFORCE` in Helm and Kustomize, `AUDIT` in the binary. Set `AUDIT` to log unauthorized callers and issue for them anyway. |
| `CERT_AUTH_ALLOWED_IDENTITIES` (`--allowed-identities`) | `nico-rest-cert-manager.authorization.allowedIdentities` | Site Manager's ID in Helm and Kustomize, empty in the binary. `ENFORCE` won't start with an empty list. |
| `CERT_AUTH_CLIENT_CA_FILE` (`--client-ca-file`) | `nico-rest-cert-manager.authorization.clientCaSecretName` or `nico-rest-cert-manager.authorization.clientCaFile` | Empty trusts the effective signing CA. The Secret option mounts `ca.crt` at `/etc/pki/client-ca/ca.crt`; the path option reads an existing mount. Set only one. |
| `CREDS_MANAGER_CLIENT_CERT_PATH` / `CREDS_MANAGER_CLIENT_KEY_PATH` (`--creds-manager-client-cert-path` / `--creds-manager-client-key-path`) | `nico-rest-site-manager.clientCertificate.secretName` | Helm and Kustomize mount `/etc/credsmgr-client/tls.crt` and `/etc/credsmgr-client/tls.key` from `site-manager-client-tls`. The binary defaults to neither, which only works with `AUDIT` or an older REST Cert Manager. |

Modes must be uppercase `AUDIT` or `ENFORCE`; surrounding whitespace is ignored.
Identities must be exact, unique SPIFFE URIs with a nonempty path, without
wildcards. Helm takes a list; repeat the CLI flag or comma-separate the flag or
environment value. Invalid modes or identities prevent startup. Set both client
certificate paths or neither; a partial, unreadable, or invalid pair prevents
Site Manager from starting.

Helm generates the client URI as
`spiffe://<global.spiffe.trustDomain>/<namespace>/sa/<service-account>`; the trust
domain defaults to `nico.local`. `nico-rest-site-manager.clientCertificate.spiffeID`
overrides that URI. It must match REST Cert Manager's allowlist; the umbrella
chart rejects a mismatch when both subcharts are enabled. Kustomize uses
`spiffe://nico.local/nico-rest/sa/nico-rest-site-manager`; change both
`base/site-manager/client-certificate.yaml` and `base/cert-manager/deployment.yaml`
when changing the namespace or identity.

Under `nico-rest-site-manager.clientCertificate`, `duration` defaults to `2160h`,
`renewBefore` to `360h`, and `enabled` to `true`. `issuerRef` overrides the client
certificate issuer only; an empty map uses `global.certificate.issuerRef`.
An override replaces the whole reference rather than merging with the global one.
Set its `name`, `kind`, and `group` to select a dedicated client issuer without
changing the serving or Temporal certificate issuers. With `enabled: false`,
provision the required Secret yourself: it needs `tls.crt` and `tls.key`, client-auth usage, exactly one
allowed SPIFFE URI, and a chain to REST Cert Manager's trusted client CA.

Site Manager requires an HTTPS `--creds-manager-url` and connects to it
directly. It doesn't follow redirects or use proxy environment variables.

#### Trust and certificate lifetimes

The client certificate issuer must match REST Cert Manager's trusted client
CA. With Helm, set `nico-rest-site-manager.clientCertificate.issuerRef` and
either the client CA Secret or an already mounted PEM bundle above. When the signing CA is
external, such as Vault, use these client CA settings to trust the client issuer
independently of the signing CA. A missing Secret or `ca.crt` key prevents the
pod from starting. Restart REST Cert Manager after changing its
client CA bundle, and Site Manager after changing its server CA bundle. Follow
the CA rotation procedure above before dropping an old CA.

With Kustomize, change `spec.issuerRef` in
`base/site-manager/client-certificate.yaml`. In `base/cert-manager/deployment.yaml`,
mount the client CA bundle and set `CERT_AUTH_CLIENT_CA_FILE` to its path.

The default cert-manager.io installation auto-approves requests to the
`nico-rest-ca-issuer` ClusterIssuer, so anyone able to request certificates from
it can request Site Manager's URI and other identities signed by that CA.
Restrict issuance with
[approval policy](https://cert-manager.io/docs/policy/approval/). A dedicated
client CA with restricted issuance isolates this endpoint, but does not prevent
an unrestricted ClusterIssuer from issuing Site Agent or Temporal certificates
directly. A namespaced Issuer sharing the same CA does not close that path.
Certificates issued by REST Cert Manager have DNS identities and no SPIFFE URI,
so they cannot pass this identity check.

The request's `ttl` is an integer number of hours; zero or omission selects
2160 hours (90 days). Requests with a nonempty `app`, including Site Agent
credentials, accept 1 to 2160 hours. Other requests accept 1 to 8760 hours
(365 days). Values outside these ranges return HTTP 400. These limits do not
revoke existing certificates.

REST Cert Manager's serving certificate lasts one year and renews on the first
TLS handshake within seven days of expiry. Failed renewals retain an unexpired
certificate and retry on a handshake after one hour; expired certificates are
rejected until renewal succeeds.

### Apply

Apply the CRD first, then the rest:

```bash
kubectl apply -f deploy/kustomize/base/site-manager/site-crd.yaml

# Edit deploy/kustomize/overlays/site-manager/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/site-manager | kubectl apply -f -

kubectl rollout status deployment/nico-rest-site-manager -n nico-rest
```

---

## Step 11 — Deploy `nico-rest-api`

### What it is

The main NICo REST API server. It is the northbound interface for all NICo operations — managing sites, hardware inventory, machine validation, and OS imaging. It authenticates requests via Keycloak JWTs, persists state to PostgreSQL, and dispatches long-running operations to Temporal workflows. It exposes:

- Port **8388** (HTTP) — REST API, versioned at `/v2`
- Port **9360** (HTTP) — Prometheus metrics

### Manifests

| File | Contents |
|---|---|
| `base/api/deployment.yaml` | Deployment `nico-rest-api` |
| `base/api/configmap.yaml` | ConfigMap `nico-rest-api-config` — full application `config.yaml` |
| `base/api/service.yaml` | ClusterIP Service on `:8388` + NodePort `30388` for external access |

The `nico-rest-api` Helm chart also sets `GOMEMLIMIT` on this Deployment, which the Kustomize base does not. Refer to [GOMEMLIMIT Defaults in the Helm Charts](#gomemlimit-defaults-in-the-helm-charts).

### Application configuration (`base/api/configmap.yaml`)

Key sections in `config.yaml`:

```yaml
api:
  name: nico
  route:
    version: v2

db:
  host: postgres.postgres
  port: 5432
  name: nico
  user: nico # Password comes from secret `db-creds`

temporal:
  host: temporal-frontend.temporal
  port: 7233
  serverName: server.temporal.local
  namespace: cloud # `site` for Site Worker
  queue: cloud # `site` for Site Worker
  tls:
    enabled: true
    certPath: /var/secrets/temporal/certs/tls.crt
    keyPath: /var/secrets/temporal/certs/tls.key
    caPath: /var/secrets/temporal/certs/ca.crt
  encryptionKeyPath: /var/secrets/temporal/encryption-key

siteManager:
  enabled: true
  svcEndpoint: "https://nico-rest-site-manager:8100/v1/site"

keycloak:
  enabled: true
  baseURL: http://keycloak:8082
  externalBaseURL: http://localhost:8082   # browser-facing URL for OIDC redirects
  realm: nico-dev
  clientID: nico-api
  clientSecretPath: /var/secrets/keycloak/client-secret
```

### Secrets mounted at runtime

| Secret | Mount path | Description |
|---|---|---|
| `keycloak-client-secret` | `/var/secrets/keycloak/client-secret` | Keycloak OIDC client secret |
| `temporal-encryption-key` | `/var/secrets/temporal/encryption-key` | Temporal payload encryption key |
| `temporal-client-cloud-certs` | `/var/secrets/temporal/certs/` | Temporal mTLS client certs (`tls.crt`, `tls.key`, `ca.crt`) |

### Apply

```bash
# Edit deploy/kustomize/overlays/api/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/api | kubectl apply -f -

kubectl rollout status deployment/nico-rest-api -n nico-rest
```

The API is reachable at `http://<node-ip>:30388` via NodePort, or at `nico-rest-api.nico-rest:8388` within the cluster.

### API transport and production exposure

The API pod and Kubernetes Service serve HTTP on port `8388`. Applying these
Kustomize manifests does not enable TLS for that backend. The NodePort is also
plaintext HTTP and should not be exposed to production clients.

For production access, terminate TLS at an ingress, load balancer, or other TLS
front door and route its upstream traffic to
`http://nico-rest-api.nico-rest.svc.cluster.local:8388`. TLS exposure is opt-in;
it does not change the backend protocol. The canonical
[NICo REST ingress setup](../../docs/getting-started/quick-start.md#optional-expose-nico-rest-over-tls-with-ingress)
documents the chart configuration, DNS record, certificate, and client CA trust
requirements.

---

## Step 12 — Deploy `nico-rest-workflow`

### What it is

Two Temporal worker deployments that execute the workflow and activity logic for NICo REST. They share one image (`nico-rest-workflow`) but listen on different Temporal namespaces and queues:

- **`nico-rest-cloud-worker`** — handles system workflows in Temporal namespace: `cloud` and queue: `cloud`. This includes Site health monitoring, Site Agent mTLS cert renewal workflows.
- **`nico-rest-site-worker`** — handles Site workflows in Temporal namespace `site`, queue `site`. This processes data sent from Site Agents e.g. object inventory.

Both workers connect to PostgreSQL for state persistence and to Temporal over mTLS.

### Manifests

| File | Contents |
|---|---|
| `base/workflow/deployment.yaml` | Two Deployments: `nico-rest-cloud-worker` and `nico-rest-site-worker` |
| `base/workflow/configmap.yaml` | ConfigMap `nico-rest-workflow-config` — shared `config.yaml` |

### Application configuration (`base/workflow/configmap.yaml`)

```yaml
db:
  host: postgres.postgres
  port: 5432
  name: nico
  user: nico # Password comes from secret `db-creds`

temporal:
  host: temporal-frontend.temporal
  port: 7233
  serverName: server.temporal.local
  namespace: cloud   # overridden per-deployment via TEMPORAL_NAMESPACE env var
  queue: cloud       # overridden per-deployment via TEMPORAL_QUEUE env var
  tls:
    enabled: true
    certPath: /var/secrets/temporal/certs/tls.crt
    keyPath: /var/secrets/temporal/certs/tls.key
    caPath: /var/secrets/temporal/certs/ca.crt
  encryptionKeyPath: /var/secrets/temporal/encryption-key

siteManager:
  svcEndpoint: "https://nico-rest-site-manager:8100/v1/site"
```

Each deployment sets `TEMPORAL_NAMESPACE` and `TEMPORAL_QUEUE` environment variables that override the config file values at runtime.

The cloud worker uses `siteManager.svcEndpoint` to roll each Site's OTP when its Site Agent Temporal certificate is within `10` days of expiry. If it is empty, the daily rotation run fails without rotating any Site.

The site worker sets the `site` namespace retention to `temporal.siteNamespace.retention` on startup, `72h` by default. That's how long failed, canceled, terminated, and timed out workflows are kept. An hourly cron deletes successful inventory workflows sooner, once they are older than `temporal.siteNamespace.successfulInventoryRetention`, `24h` by default. It has to be shorter than a nonzero `temporal.siteNamespace.retention`, otherwise the cloud and site workers exit on startup. Set either value to `0` to turn it off. If Temporal rejects the retention update, the worker logs a warning and starts anyway. If the cron can't be started, the worker exits before it polls, so the pod restarts and tries again. Temporal only applies a new retention to workflows that close after the change.

Each worker pod runs at most `worker.maxConcurrentActivityExecutionSize` activities at once. The default is `128` for each pod of the cloud worker and of the site worker, and a set value applies to both workers. It accepts `1` to `1000`, and a value outside that range makes the cloud worker and the site worker exit on startup.

### Worker resources and sizing

The `nico-rest-workflow` Helm chart defaults the site worker to limits of `2000m` CPU and `2Gi` memory, and the cloud worker to `500m` and `512Mi`. The chart sets `GOMEMLIMIT` on each worker to 85 percent of its `resources.limits.memory`, rounded down to whole MiB, and sets none when that limit is absent or is not a whole number of `Mi` or `Gi`, such as `1.5Gi` or `2G`. At the defaults, it sets `1740MiB` on the site worker and `435MiB` on the cloud worker. A `GOMEMLIMIT` key in `extraEnv`, `siteWorker.extraEnv`, or `cloudWorker.extraEnv` replaces the derived value, and the worker's key wins over the shared key. Quote the value, for example `"1500MiB"`, or `"off"` for no limit.

The Kustomize base in `base/workflow/deployment.yaml` gives both workers limits of `500m` CPU and `512Mi` memory and does not set `GOMEMLIMIT`, so set the site worker limits and `GOMEMLIMIT` in an overlay.

On a [simulated site of 1,112 racks (20,016 hosts)](../../docs/development/machine-a-tron-scale-testing.md#20000-host-simulated-fleet) with the default 3-minute inventory schedule, one site worker pod at the chart's default limits finished every cycle of about 1,300 page workflows, whether `worker.maxConcurrentActivityExecutionSize` was `32` or `128`, with none longer than 30 seconds, and with the setting at `32` its working set stayed under 200 MiB from a fresh start. At `500m` CPU and `1Gi` with the setting at `32`, one pod did not keep up and was killed for memory five times in 12 minutes, and three pods finished every cycle. At `1000m` CPU and `2Gi` with the setting at `128`, one pod was CPU-bound and its working set reached about 1.8 GiB.

When one pod at the default limits started with a whole cycle of page workflows open, its working set peaked at 1.42 to 1.65 GiB in the first minute. Without `GOMEMLIMIT`, 2 of 7 such starts were killed for memory and recovered after one restart, and with `GOMEMLIMIT=1740MiB`, none of 6 was killed. At such a start, each open page workflow holds one page of inventory, and `worker.maxConcurrentActivityExecutionSize` limits running activities, not open page workflows, so with more hosts or more sites, raise `siteWorker.resources.limits.memory` or add site worker replicas.

On a 1-minute schedule, one pod at the chart defaults completed 7,454 of 7,459 page workflows in an 8-minute window, with 5 still running at its end, none longer than 10 seconds, an average of 1.0 CPU cores, and a working set under 200 MiB. At that schedule the Site Agent published machine inventory every 2 minutes, because one machine collection run took longer than a minute at this size. Each steady-state configuration was measured once, over about four cycles, and real hardware (larger pages), more than one site, and the cloud worker under load were not measured.

### Secrets mounted at runtime

| Secret | Description |
|---|---|
| `temporal-encryption-key` | Must match the key used by the API — same key decrypts the same payloads |
| `temporal-client-cloud-certs` | Same cert as the API; Temporal authorizes by client cert CN |

### Apply

```bash
# Edit deploy/kustomize/overlays/workflow/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/workflow | kubectl apply -f -

kubectl rollout status deployment/nico-rest-cloud-worker -n nico-rest
kubectl rollout status deployment/nico-rest-site-worker -n nico-rest
```

---

## Step 13 — Deploy `nico-rest-site-agent`

### What it is

The site agent (formerly Elektra) is the component that runs at a remote site and bridges it back to the NICo REST control plane. It connects to the NICo core gRPC API to collect hardware inventory, and connects to Temporal (on the `site` queue in a per-site namespace named after the site UUID) to receive and execute site-specific workflow tasks like OS imaging and machine configuration.

The site agent bootstrap flow is:

1. On first start it reads `site-registration` secret for `site-uuid`, `otp`, and `creds-url`.
2. It calls `nico-rest-site-manager` at `creds-url` with the OTP to fetch its Temporal client certificates.
3. The received certs are written back into the `temporal-client-site-agent-certs` secret.
4. The agent then connects to Temporal using those certs and starts polling its site-specific namespace and queue.

The StatefulSet probes the agent on port `8080`. The agent checks Temporal and Core gRPC every `30s`, and Flow gRPC too when `FLOW_GRPC_ENABLED` is `true`. `/readyz` reports the latest results, so it succeeds only while its Temporal worker runs and every checked dependency is reachable. The same results back the `nico_rest_site_agent_temporal_connection_status`, `nico_rest_site_agent_carbide_health_status`, `nico_rest_site_agent_flow_grpc_health_status`, and `nico_rest_site_agent_health_status` metrics. `/healthz` fails once a Temporal connection attempt fails or the Temporal SDK stops the worker, and passes while an attempt is still in progress. It also fails once `site-registration` holds a `site-uuid` or `otp` the agent did not apply itself, as after a re-pair, because the agent reads that secret only at startup. Either way Kubernetes restarts the agent after three failed liveness probes, whether or not it is Ready. Until a site is configured below, the agent is not Ready and restarts after each failed connection attempt. So its pod shows `CrashLoopBackOff` between those restarts.

Use the following gauges for aggregate and Temporal health queries and alerts. Their values can increase or decrease as health changes. The existing counter families remain available for compatibility. The Core and Flow gRPC health metrics listed above are already gauges.

| Health | Gauge | Retained Counter |
|---|---|---|
| Aggregate Site Agent health: `0` unhealthy, `1` healthy | `nico_rest_site_agent_health` | `nico_rest_site_agent_health_status` |
| Temporal connection health: `0` unhealthy, `1` healthy; `2` reserved for unknown | `nico_rest_site_agent_temporal_connection_health` | `nico_rest_site_agent_temporal_connection_status` |

These names use the default `nico_rest_site_agent` namespace. The optional `METRICS_NAMESPACE` environment variable changes that prefix in both gauge and retained counter names. The `-metricsNamespace` flag overrides the environment variable; an empty final value uses the default namespace.

The Site Agent exposes the stored Temporal component status unchanged. Initialization sets it to `0`, and connection and health checks write `0` or `1`. The shared component encoding reserves `2` for unknown; Temporal's production status updates do not produce it.

Each agent pod also reports its own bootstrap, Temporal, and Core gRPC state as JSON at `/status`. [Check a Site Agent pod](../../docs/playbooks/stuck_objects/site_controller_health.md#check-a-site-agent-pod) shows how to reach one pod and describes each field.

### Manifests

| File | Contents |
|---|---|
| `base/site-agent/statefulset.yaml` | StatefulSet `nico-rest-site-agent` |
| `base/site-agent/configmap.yaml` | ConfigMap `nico-rest-site-agent-config` — env vars |
| `base/site-agent/certificate.yaml` | cert-manager `Certificate` `core-grpc-client-site-agent-certs` — SPIFFE gRPC client cert |
| `base/site-agent/site-registration-secret.yaml` | Secret `site-registration` — bootstrap credentials |
| `base/site-agent/temporal-client-site-agent-certs.yaml` | Secret `temporal-client-site-agent-certs` — placeholder, populated by bootstrap |
| `base/site-agent/rbac.yaml` | ServiceAccount + Role/RoleBinding — needs access to Secrets and CertificateRequests |
| `base/site-agent/service.yaml` | ClusterIP Service on ports 8080 (http) and 2112 (metrics) |

### Key environment variables (`base/site-agent/configmap.yaml`)

| Variable | Default | Description |
|---|---|---|
| `CORE_GRPC_ADDRESS` | `""` (empty) | NICo Core gRPC endpoint — **set this to your Core gRPC server address in production**. Empty falls back to the binary's in-cluster default; the local kind flow injects the mock-core address via the Makefile. |
| `CORE_GRPC_SEC_OPT` | `0` | Core gRPC security mode (`0` insecure, `1` server TLS, `2` mutual TLS) |
| `CLUSTER_ID` | `00000000-0000-4000-8000-000000000001` | Site UUID — **must match a registered site** |
| `TEMPORAL_HOST` | `temporal-frontend.temporal` | Temporal frontend host |
| `TEMPORAL_PORT` | `7233` | Temporal frontend port |
| `TEMPORAL_SERVER` | `interservice.server.temporal.local` | Temporal TLS server name |
| `TEMPORAL_PUBLISH_NAMESPACE` | `site` | Temporal namespace for publishing (site-side workflows) |
| `TEMPORAL_SUBSCRIBE_NAMESPACE` | `00000000-0000-4000-8000-000000000001` | Per-site Temporal namespace — **must match site UUID** |
| `TEMPORAL_SUBSCRIBE_QUEUE` | `site` | Temporal task queue the agent polls in its per-site namespace. Cloud sends Site workflows to the `site` queue, so this **must be `site`** |
| `TEMPORAL_INVENTORY_SCHEDULE` | `@every 3m` | How often the agent reports hardware inventory, as an `@every <duration>` schedule. The agent reports this interval to Cloud as staleness window. A schedule slower than `5m`, or in any other format, is rejected at startup |
| `TEMPORAL_CERT_PATH` | `/etc/temporal-certs` | Path to mounted Temporal TLS certs |
| `BOOTSTRAP_SECRET_NAME` | `site-registration` | Name of the registration Secret mounted at `/etc/sitereg`. When Cloud rotates the Temporal certificate, the Site Agent writes the new OTP to this Secret's `otp` key. The binary falls back to `bootstrap-info` when it is unset |

### Optional environment variables

The base ConfigMap does not set the variables in this table, so the Site Agent uses its built-in defaults. To change one, add it to the `nico-rest-site-agent-config` ConfigMap. The `nico-rest-site-agent` Helm chart sets none of them either. With the chart, set `envConfig.<NAME>`, which the chart renders into that ConfigMap.

Each setting applies to one Site Agent pod. The Site Agent reads the settings at startup. A Helm upgrade that changes the rendered ConfigMap restarts the pods. Editing the ConfigMap directly, including with the Kustomize base, takes effect after the pods restart. Refer to [Site Agent resources and sizing](#site-agent-resources-and-sizing).

An unset or empty variable uses the default. A flag overrides a parsed environment value. The Site Agent checks the range of the resulting value after parsing flags. Zero is outside every range, and values are never clamped.

- A malformed environment value stops startup before flag parsing. The log contains `error loading config, <NAME> "<value>" is not a valid integer`.
- A malformed flag value reports `invalid value "<value>" for flag -<flag>: parse error`, followed by flag usage.
- A final `TEMPORAL_WORKER_*` value outside its range reports `error loading config, <NAME> (flag -<flag>) <value> must be between <minimum> and <maximum>`.
- A final `INVENTORY_CLOUD_PAGE_SIZE` value outside its range reports `error loading config, INVENTORY_CLOUD_PAGE_SIZE <value> must be at least 1` or `error loading config, INVENTORY_CLOUD_PAGE_SIZE <value> exceeds the 100 maximum`.

| Variable | Binary default | Range | Description |
|---|---|---|---|
| `INVENTORY_CLOUD_PAGE_SIZE` | `25` | `1` to `100` | Starting item count per Cloud inventory page. Flag `-inventoryCloudPageSize`. |
| `TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_POLLERS` | `10` | `1` to `20` | Maximum activity task pollers. Each holds one long poll to Temporal. Flag `-temporalWorkerMaxConcurrentActivityPollers`. |
| `TEMPORAL_WORKER_MAX_CONCURRENT_WORKFLOW_TASK_POLLERS` | `10` | `2` to `20` | Maximum workflow task pollers. Each holds one long poll to Temporal. The SDK rejects `1`. Flag `-temporalWorkerMaxConcurrentWorkflowTaskPollers`. |
| `TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_EXECUTION_SIZE` | `128` | `1` to `1000` | Maximum concurrent activities per pod. This caps concurrency and does not bound memory. Flag `-temporalWorkerMaxConcurrentActivityExecutionSize`. |

The Site Agent lowers the starting page size when it can split a page to fit the Temporal payload budget. A single item or a page carrying the site-wide ID list can still exceed the budget. `INVENTORY_CLOUD_PAGE_SIZE` applies to every paged inventory except five. Expected Machine, Expected Switch, and Expected Power Shelf start at up to 100 items per page. Expected Rack and Expected Rack Group keep a fixed size of 25. Site configuration inventory uses one unpaged message.

Cloud fetches SSH Key Group recovery details in batches of up to 25 IDs. If Core's `max_find_by_ids` is lower than 25, set `INVENTORY_CLOUD_PAGE_SIZE` at or below that limit to keep recovery requests within it.

The Cloud activity timeout was sized for 25 items per page. It is 60 seconds for most inventories and 5 minutes for SSH Key Group. Larger pages can exceed that timeout, particularly for Instance Type, Machine, and Instance database work or SSH Key Group calls back to the Site. Cloud retries a timed-out page once. If the retry also times out, Cloud does not finish applying that page in that cycle.

### Site Agent resources and sizing

The `nico-rest-site-agent` Helm chart defaults each Site Agent pod to requests of `100m` CPU and `128Mi` memory and limits of `1000m` CPU and `1Gi` memory, under `resources`. At startup, the Go runtime reads `GOMEMLIMIT` as a soft memory limit. The chart derives it from 85 percent of `resources.limits.memory`, rounded down to whole MiB. At the default limit, it sets `870MiB`. The chart omits the derived value when the memory limit is absent, its format differs from a whole number of `Mi` or `Gi` with at most nine digits, or the result is below 1 MiB.

Set `envConfig.GOMEMLIMIT` to a quoted string to override the derived value. For example, use `"1500MiB"` or use `"off"` or `""` to disable the soft limit. A `null` value uses the derived value. Other non-string values fail to render with `envConfig.GOMEMLIMIT must be a quoted string, for example "1500MiB" or "off"`.

The chart passes strings to the Go runtime without validating their format. Go accepts a nonnegative integer byte count with an optional `B`, `KiB`, `MiB`, `GiB`, or `TiB` suffix, plus the special values `off` and the empty string. A value such as `1Gi` stops the Site Agent at startup.

A change to `resources`, including a chart upgrade that changes these defaults, changes the pod template, so the pods restart. The pod template also carries a `checksum/config` annotation, the checksum of the rendered Site Agent ConfigMap. A `helm upgrade` that changes the rendered ConfigMap changes the annotation, so the pods restart. Examples are a change to `envConfig.GOMEMLIMIT`, `envConfig.INVENTORY_CLOUD_PAGE_SIZE`, or an `envConfig.TEMPORAL_WORKER_*` value. The checksum covers the ConfigMap labels, which include the chart version, so an upgrade to another chart version also restarts the pods. The StatefulSet does not replace a pod that is not Ready. Delete that pod to apply the change, as in [Configuring a site for bootstrap](#configuring-a-site-for-bootstrap). A change made to the ConfigMap directly, such as with `kubectl patch`, does not change the annotation and does not restart the pods.

The Kustomize base in `base/site-agent/statefulset.yaml` keeps limits of `500m` CPU and `512Mi` memory and sets no `GOMEMLIMIT`. To use the chart defaults with Kustomize, set the limits and `GOMEMLIMIT` in an overlay.

Site Agent CPU and memory use at the default limits was not measured.

### Secrets mounted at runtime

| Secret | Mount path | Description |
|---|---|---|
| `site-registration` | `/etc/sitereg` | `site-uuid`, `otp`, `creds-url`, `cacert` for bootstrap |
| `core-grpc-client-site-agent-certs` | `/etc/nico` | SPIFFE cert for gRPC to NICo core (optional, issued by cert-manager) |
| `temporal-client-site-agent-certs` | `/etc/temporal-certs` | Temporal mTLS certs: `otp`, `cacertificate`, `certificate`, `key` — populated during bootstrap |

### SPIFFE gRPC certificate

The `certificate.yaml` resource issues a cert-manager `Certificate` with SPIFFE URI:

```text
spiffe://nico.local/nico-rest/sa/nico-rest-site-agent
```

This is the client identity the site agent presents when connecting to the NICo core gRPC API.

### Configuring a site for bootstrap

After registering a site through the API, patch the `site-registration` secret with the real site UUID, OTP (from the `Site` CR status), and CA cert:

```bash
SITE_UUID=<your-site-uuid>
OTP=<otp-from-site-cr-status>
CA_B64=$(kubectl get secret ca-signing-secret -n nico-rest -o jsonpath='{.data.tls\.crt}')

kubectl patch secret site-registration -n nico-rest --type='json' -p="[
  {\"op\": \"replace\", \"path\": \"/data/site-uuid\", \"value\": \"$(echo -n $SITE_UUID | base64)\"},
  {\"op\": \"replace\", \"path\": \"/data/otp\", \"value\": \"$(echo -n $OTP | base64)\"},
  {\"op\": \"replace\", \"path\": \"/data/cacert\", \"value\": \"$CA_B64\"}
]"

# Also update CLUSTER_ID in the configmap to match SITE_UUID
kubectl patch configmap nico-rest-site-agent-config -n nico-rest --type='json' -p="[
  {\"op\": \"replace\", \"path\": \"/data/CLUSTER_ID\", \"value\": \"$SITE_UUID\"},
  {\"op\": \"replace\", \"path\": \"/data/TEMPORAL_SUBSCRIBE_NAMESPACE\", \"value\": \"$SITE_UUID\"},
  {\"op\": \"replace\", \"path\": \"/data/TEMPORAL_SUBSCRIBE_QUEUE\", \"value\": \"site\"}
]"

kubectl delete pod -l app=nico-rest-site-agent -n nico-rest
```

Deleting the pod applies the new configuration right away. A `kubectl rollout restart` would not, because a StatefulSet only replaces a pod that is Ready.

### Apply

```bash
# Edit deploy/kustomize/overlays/site-agent/kustomization.yaml to set your image
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/site-agent | kubectl apply -f -
```

---

## GOMEMLIMIT Defaults in the Helm Charts

At startup, the Go runtime reads `GOMEMLIMIT` as a soft memory limit. The `nico-rest-api`, `nico-rest-site-manager`, `nico-rest-cert-manager`, and `nico-mcp` Helm charts set it on the container to 85 percent of `resources.limits.memory`, rounded down to whole MiB. The limits in each chart's `values.yaml` are defaults, and the derived value follows the limit you set.

| Chart | Default `resources.limits.memory` | Derived `GOMEMLIMIT` |
|---|---|---|
| `nico-rest-api` | `512Mi` | `435MiB` |
| `nico-rest-site-manager` | `256Mi` | `217MiB` |
| `nico-rest-cert-manager` | `256Mi` | `217MiB` |
| `nico-mcp` | `256Mi` | `217MiB` |

The chart sets no `GOMEMLIMIT` when the memory limit is absent, when its format differs from a whole number of `Mi` or `Gi` with at most nine digits, such as `1.5Gi` or `2G`, or when the result is below 1 MiB.

A `GOMEMLIMIT` key in the chart's `extraEnv` wins over the derived value, and the variable renders once. Set it to a quoted string, for example `"1500MiB"`, or `"off"` for no soft limit. A `null` value uses the derived value. Other non-string values, such as an unquoted `off` in a values file or a bare number, fail to render with `extraEnv.GOMEMLIMIT must be a quoted string, for example "1500MiB" or "off"`. On the command line, pass a bare byte count with `--set-string`. The chart passes strings to the Go runtime without validating their format. Refer to [Site Agent resources and sizing](#site-agent-resources-and-sizing) for the formats that the Go runtime accepts.

The `nico-rest` umbrella chart takes these values under the subchart name, for example `nico-rest-api.extraEnv.GOMEMLIMIT`. The `nico-mcp` chart is installed on its own and takes them at the top level.

When the chart derives a value, upgrading an existing release to a chart revision with this default adds `GOMEMLIMIT` to the Deployment's pod template, so its pods restart once. A release that already sets `GOMEMLIMIT` in `extraEnv` keeps its value, and its pod template stays the same.

The Kustomize bases for `nico-rest-api`, `nico-rest-site-manager`, and `nico-rest-cert-manager` set no `GOMEMLIMIT`. To use one with Kustomize, set it in an overlay.

The workflow workers and the Site Agent derive `GOMEMLIMIT` the same way in their own charts, with their own override keys. Refer to [Worker resources and sizing](#worker-resources-and-sizing) and [Site Agent resources and sizing](#site-agent-resources-and-sizing).

---

## Building and Pushing Images

Before deploying, build and push the images to a registry accessible from your cluster.

### Build all images

```bash
make docker-build
```

By default images are tagged `localhost:5000/<name>:latest`. Override for your registry:

```bash
make docker-build IMAGE_REGISTRY=my-registry.example.com/nico IMAGE_TAG=v1.0.0
```

### Available images

| Image | Description |
|---|---|
| `nico-rest-api` | Main REST API server (port 8388) |
| `nico-rest-workflow` | Temporal workflow workers (cloud-worker and site-worker) |
| `nico-rest-site-manager` | Site lifecycle manager |
| `nico-rest-site-agent` | On-site agent |
| `nico-rest-db` | Database migrations (runs to completion) |
| `nico-rest-cert-manager` | Internal PKI certificate manager |

### Authenticate and push

**AWS ECR:**

```bash
aws ecr get-login-password --region us-east-1 \
  | docker login --username AWS --password-stdin 123456789.dkr.ecr.us-east-1.amazonaws.com
```

**Google Artifact Registry:**

```bash
gcloud auth configure-docker
```

**Azure Container Registry:**

```bash
az acr login --name myregistry
```

**Push after building:**

```bash
REGISTRY=my-registry.example.com/nico
TAG=v1.0.0

make docker-build IMAGE_REGISTRY=$REGISTRY IMAGE_TAG=$TAG

for image in nico-rest-api nico-rest-workflow nico-rest-site-manager \
             nico-rest-site-agent nico-rest-db nico-rest-cert-manager; do
    docker push "$REGISTRY/$image:$TAG"
done
```

---

## Image Registry Configuration

Each overlay in `deploy/kustomize/overlays/` has an `images:` stanza that must be updated to point to your registry before applying:

```yaml
# Example: deploy/kustomize/overlays/api/kustomization.yaml
images:
  - name: nico-rest-api
    newName: <your-registry>/nico-rest-api   # ← update this
    newTag: <your-tag>                          # ← update this
```

For a private registry that requires authentication, replace the `image-pull-secret`:

```bash
kubectl create secret docker-registry image-pull-secret \
  --namespace nico-rest \
  --docker-server=<your-registry> \
  --docker-username=<username> \
  --docker-password=<password> \
  --dry-run=client -o yaml | kubectl apply -f -
```

---

## Applying Overlays

Each overlay in `deploy/kustomize/overlays/` deploys a single component and assumes its dependencies already exist. The general apply pattern is:

```bash
kubectl kustomize --load-restrictor LoadRestrictionsNone \
  deploy/kustomize/overlays/<component> | kubectl apply -f -
```

| Overlay | What it deploys |
|---|---|
| `overlays/cert-manager` | `nico-rest-cert-manager` Deployment + Service + ServiceAccount without API token mounting |
| `overlays/api` | `nico-rest-api` Deployment + Services + ConfigMap |
| `overlays/workflow` | `nico-rest-cloud-worker` + `nico-rest-site-worker` Deployments + ConfigMap |
| `overlays/site-manager` | `nico-rest-site-manager` Deployment + Service + Certificate + RBAC |
| `overlays/site-agent` | `nico-rest-site-agent` StatefulSet + Service + Certificates + RBAC |
| `overlays/db` | `nico-rest-db-migration` Job |

---

## Interacting with a Deployed Cluster

### CLI (`nicocli`)

`nicocli` is a command-line client that wraps the full REST API. It handles environment selection, Keycloak login, and token refresh automatically.

```bash
make nico-cli             # build and install to $GOPATH/bin
nicocli init              # generate ~/.nico/config.yaml
```

Create a config per environment (`~/.nico/config.yaml`, `~/.nico/config.staging.yaml`, `~/.nico/config.prod.yaml`), then use the interactive TUI:

```bash
nicocli tui
```

Or run commands directly for scripting:

```bash
nicocli --config ~/.nico/config.yaml site list
```

See [cli/README.md](../cli/README.md) for the full configuration reference and command list.

### Getting an access token

```bash
TOKEN=$(curl -s -X POST "http://<keycloak-host>/realms/nico-dev/protocol/openid-connect/token" \
  -H "Content-Type: application/x-www-form-urlencoded" \
  -d "client_id=nico-api" \
  -d "client_secret=<keycloak-client-secret>" \
  -d "grant_type=password" \
  -d "username=admin@example.com" \
  -d "password=adminpassword" | jq -r .access_token)
```

### Example API calls

```bash
# Health check
curl -s http://<api-host>:8388/healthz -H "Authorization: Bearer $TOKEN" | jq .

# Get current tenant
curl -s "http://<api-host>:8388/v2/org/<org>/nico/tenant/current" \
  -H "Authorization: Bearer $TOKEN" | jq .

# List sites
curl -s "http://<api-host>:8388/v2/org/<org>/nico/site" \
  -H "Authorization: Bearer $TOKEN" | jq .
```

---

## Secrets Reference

| Secret | Namespace | Created by | Required by |
|---|---|---|---|
| `ca-signing-secret` | `nico-rest` | Operator (Step 2) | `nico-rest-cert-manager`, `nico-rest-ca-issuer`, `nico-rest-site-manager` (`tls.crt` only) |
| `image-pull-secret` | `nico-rest` | `base/common/image-pull-secret.yaml` | All workload pods |
| `db-creds` | `nico-rest` | `base/common/db-creds.yaml` | `nico-rest-db-migration`, `nico-rest-api`, workflow workers |
| `keycloak-client-secret` | `nico-rest` | `base/common/keycloak-client-secret.yaml` | `nico-rest-api` |
| `temporal-encryption-key` | `nico-rest` | `base/common/temporal-encryption-key.yaml` | `nico-rest-api`, workflow workers |
| `temporal-client-cloud-certs` | `nico-rest` | cert-manager via `base/common/temporal-client-cloud-cert.yaml` | `nico-rest-api`, workflow workers |
| `site-manager-tls` | `nico-rest` | cert-manager via `base/site-manager/certificate.yaml` | `nico-rest-site-manager` |
| `core-grpc-client-site-agent-certs` | `nico-rest` | cert-manager via `base/site-agent/certificate.yaml` | `nico-rest-site-agent` |
| `temporal-client-site-agent-certs` | `nico-rest` | Populated by site-agent bootstrap | `nico-rest-site-agent` |
| `site-registration` | `nico-rest` | `base/site-agent/site-registration-secret.yaml` + operator patch | `nico-rest-site-agent` |
| `admin-creds` | `postgres` | `base/postgres/admin-creds.yaml` | `postgres` StatefulSet |
| `db-creds` | `temporal` | `base/temporal-helm/db-creds.yaml` | Temporal Helm chart |
| `server-interservice-certs` | `temporal` | cert-manager via `base/temporal-helm/certificates.yaml` | Temporal Helm chart |
| `server-cloud-certs` | `temporal` | cert-manager via `base/temporal-helm/certificates.yaml` | Temporal Helm chart |
| `server-site-certs` | `temporal` | cert-manager via `base/temporal-helm/certificates.yaml` | Temporal Helm chart |
