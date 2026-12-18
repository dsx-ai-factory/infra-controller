# Tenant Management with Keycloak <Badge intent="info">v2.2</Badge>

Keycloak-side administration for onboarding a Tenant: creating the realm roles that
NICo reads as org membership, creating the Tenant's identity, and granting the
privileged Tenant capability.

[Tenant Management](tenant_management.md) covers the NICo side of the Day 1 workflow
with `nicocli`, and states that meeting its role and membership conditions is an
identity-provider task. This page is that task, for deployments running Keycloak.

NICo never writes to Keycloak. It reads role claims out of each request's token and
derives org membership from them, so every step below is performed against Keycloak
directly and none of it has a NICo API equivalent.

## Before You Start

You should already have:

- A NICo deployment with `keycloak.enabled: true`, which is the default for
  `helm-prereqs/setup.sh` installs.
- Keycloak realm administrator credentials. The bundled dev instance uses
  `admin` / `admin`.
- The `PROVIDER_ADMIN` role in your own org, for the NICo-side steps.

Confirm the deployment is in Keycloak mode and read the values you will need:

```bash
kubectl -n nico-rest get configmap nico-rest-api-config \
  -o jsonpath='{.data.config\.yaml}' | grep -A 9 '^keycloak:'
```

A `setup.sh` install reports:

```yaml
keycloak:
  baseURL: http://keycloak.nico-rest:8082
  clientID: nico-rest
  clientSecretPath: /var/secrets/keycloak/client-secret
  enabled: true
  externalBaseURL: http://keycloak.nico-rest:8082
  realm: nico
  serviceAccount: true
  serviceAccountOrgs:
  - ncx
```

<Warning title="Plain HTTP is for the bundled deployment only">
`setup.sh` deploys Keycloak for development and evaluation, reachable over plain HTTP on a
cluster-internal Service. Every example on this page sends a credential, either a client
secret or a password, to that `http://` endpoint, which is acceptable only because the
traffic stays inside the cluster. A production deployment has to terminate TLS and set
`baseURL` and `externalBaseURL` to the `https://` address, since the issuer NICo requires
is built from `externalBaseURL`.
</Warning>

Four of these govern the rest of this page.

`realm` is the only realm NICo reads. A single `nico-rest-api` release accepts tokens
from exactly one realm, so the Provider org and every Tenant org are realm roles inside
`nico`. There is no list-valued realm setting.

`externalBaseURL` fixes the issuer NICo requires: a token is accepted only when its `iss`
claim equals `<externalBaseURL>/realms/<realm>`, which is
`http://keycloak.nico-rest:8082/realms/nico` above. It does not constrain where you fetch
the token from, only what Keycloak must have stamped into it.

That distinction matters because the bundled Keycloak sets no `KC_HOSTNAME`, so it derives
`iss` from the hostname each request arrives on. Requesting a token at
`http://localhost:8082` therefore stamps `iss` as `http://localhost:8082/realms/nico`,
which does not match, and the API rejects it with `401`. Requesting it at the in-cluster
name is the simplest way to get a matching `iss`, which is why the examples below run from
inside the cluster.

Any client in the realm can use `client_credentials` tokens, including a Tenant's own
client. `serviceAccount: true` treats only the client that holds both
`PROVIDER_ADMIN` and `TENANT_ADMIN` in an org listed in `serviceAccountOrgs`, which is
`ncx-service` in `ncx` above, as a service account. A disconnected deployment has exactly one
service account org, a Tenant org cannot assume service account privilege. The chart defaults `serviceAccount` to
`false`.

If `keycloak.enabled` is `false`, your deployment uses the `issuers` block instead and
this page does not apply. Onboarding a Tenant is then a configuration change rather than
realm administration, and the recipe is the "Provider with Multiple Tenant IdPs" example in
[Authentication and Authorization](/rest-api-reference/authentication-and-authorization).

That page is also the authoritative field reference for the `keycloak` block itself, so use
it when you need the meaning of a setting rather than the procedure for using it.

## How NICo Derives Orgs and Roles

NICo reads the `realm_access.roles` claim and splits each realm role on a colon. The
part before the colon is the org name and the part after it is the role:

```text
acme-corp:TENANT_ADMIN     ->  org "acme-corp", role TENANT_ADMIN
acme-infra:PROVIDER_ADMIN  ->  org "acme-infra", role PROVIDER_ADMIN
```

Five properties of this mapping matter when you create roles.

- **Exactly one colon.** A role with none or with two is discarded without an error,
  which is why realm roles such as `admin` and `user` have no effect in NICo.
- **Org names are lowercased.** Use a lowercase org name, and use the same value in the
  `{org}` path segment of every request and in `api.org` in the `nicocli` config file.
- **Both role spellings are accepted.** `TENANT_ADMIN` and the legacy prefixed forms
  `NICO_TENANT_ADMIN` and `FORGE_TENANT_ADMIN` all match. The bundled realm uses the
  prefixed form. Use the unprefixed form for new roles.
- **Groups work indirectly.** Roles inherited from a Keycloak group are present in
  `realm_access.roles`, so assigning the realm role to a group and adding users to that
  group is equivalent to assigning it to each user.
- **Role changes are cached for up to one minute.** NICo stores the derived org data on
  the user record and refreshes it when it is older than that, so a role added in
  Keycloak takes effect on a request made after the cache expires.

The three roles and what each grants are listed in
[Organization & Permissions](org-permissions.md). A Tenant needs `TENANT_ADMIN` in its
own org. A Provider needs `PROVIDER_ADMIN` in the Provider org, because inviting a
Tenant, creating Allocations, and granting capabilities are all Provider-side
operations.

Human users additionally need an `oidc_id` user attribute, which is the key NICo uses to
locate or create the user record. The bundled `nico-rest` client already publishes it
through an `oidc-usermodel-attribute-mapper`, so no mapper work is required, but the
attribute has to be set on each user. Clients do not need it, because NICo uses the
token's `sub` claim when a `client_id` claim is present.

## Opening an Admin Session

The Keycloak Admin CLI ships inside the container image. Confirm it is present:

```bash
kubectl -n nico-rest exec deployment/keycloak -- \
  bash -c 'test -x /opt/keycloak/bin/kcadm.sh && echo FOUND || echo MISSING'
```

Open a shell and authenticate against the container's local listener on port `8080`:

```bash
kubectl -n nico-rest exec -it deployment/keycloak -- bash

/opt/keycloak/bin/kcadm.sh config credentials \
  --server http://localhost:8080 --realm master \
  --user admin
```

Omitting `--password` makes `kcadm` prompt for it, which keeps the value out of the
process arguments and the shell history of a pod other operators can also exec into. The
bundled instance uses `admin`. To script the login instead, set `KC_CLI_PASSWORD` for that
one command rather than passing the password as an argument. The Keycloak container holds
the bootstrap admin password in `KC_BOOTSTRAP_ADMIN_PASSWORD`, which is the admin password
until an operator changes it:

```bash
KC_CLI_PASSWORD="$KC_BOOTSTRAP_ADMIN_PASSWORD" /opt/keycloak/bin/kcadm.sh config credentials \
  --server http://localhost:8080 --realm master --user admin
```

`kcadm` does not read a password from stdin, so a heredoc or a pipe fails with
`Console is not active, but password is required`. Use the prompt or `KC_CLI_PASSWORD`. Do not export
`KC_CLI_PASSWORD` in the pod shell, because `kcadm.sh set-password` reads the same variable
as the new password and then sets it without prompting.

The admin console is an alternative for operators who prefer a UI. The bundled instance
publishes no ingress, so reach it with
`kubectl -n nico-rest port-forward svc/keycloak 8082:8082` and open
`http://localhost:8082`. Using the console for administration is fine; the in-cluster
restriction described above applies only to token requests.

## Onboarding a Tenant Org

The examples use org `acme-corp` for the Tenant and realm `nico`.

### Create the Tenant's Realm Role

```bash
/opt/keycloak/bin/kcadm.sh create roles -r nico \
  -s name=acme-corp:TENANT_ADMIN \
  -s 'description=NICo Tenant Administrator for acme-corp'
```

### Create the Tenant's Identity

This step is required. The role created above is not assigned to anyone yet. A token
carries only the realm roles of the identity that requests it, so the role needs an
identity that holds it. That identity is either a client's service-account user or a
human user.

Choose one of the two options below.

**Option A, a client credentials client.** Suited to automation, and the pattern the
bundled `ncx-service` client uses. Keycloak calls it a service-account client.

Pass the client definition on stdin rather than putting the secret in `-s secret=...`,
which would place it in shell history, process listings, and any terminal capture. Build
the JSON with an encoder rather than interpolating the secret into a string, so a secret
containing a quote, backslash, or newline cannot corrupt the payload:

```bash
CLIENT_SECRET_FILE=/path/to/client-secret

python3 -c '
import json, sys
with open(sys.argv[1]) as f:
    secret = f.read().rstrip("\n")
json.dump({
    "clientId": "acme-corp-service",
    "enabled": True,
    "publicClient": False,
    "serviceAccountsEnabled": True,
    "standardFlowEnabled": False,
    "directAccessGrantsEnabled": False,
    "secret": secret,
}, sys.stdout)
' "$CLIENT_SECRET_FILE" \
  | /opt/keycloak/bin/kcadm.sh create clients -r nico -f -

/opt/keycloak/bin/kcadm.sh add-roles -r nico \
  --uusername service-account-acme-corp-service \
  --rolename acme-corp:TENANT_ADMIN
```

**Option B, a human user.** The bundled realm ships no human users, so create one, set
`oidc_id`, and assign the role.

Keycloak enables the declarative user profile with `unmanagedAttributePolicy` set to
`DISABLED`, so `oidc_id` is not a recognized attribute and a request setting it is
accepted while the value is discarded. Allow it in the admin context once per realm
before creating any user:

```bash
/opt/keycloak/bin/kcadm.sh update users/profile -r nico \
  -s unmanagedAttributePolicy=ADMIN_EDIT
```

`ADMIN_EDIT` keeps the attribute writable through the admin API while leaving it out of
end-user profile forms, which is the policy Keycloak recommends over `ENABLED`.

Keycloak's default user profile requires `email`, `firstName`, and `lastName`, and the
password grant fails with `invalid_grant` and the description `Account is not fully set up`
when any one of them is unset.
Read the realm's own list rather than trusting this one, since a customized profile can
require more:

```bash
/opt/keycloak/bin/kcadm.sh get users/profile -r nico
```

That check runs during authentication rather than being recorded on the account, so a
user missing one still reports an empty `requiredActions` and looks complete in the Admin
UI. Note that `emailVerified` is a separate field, so setting it to `true` does not imply
`email` itself has a value. Set all three at creation:

```bash
/opt/keycloak/bin/kcadm.sh create users -r nico \
  -s username=tenant-admin@acme-corp.example \
  -s email=tenant-admin@acme-corp.example \
  -s firstName=Tenant \
  -s lastName=Admin \
  -s emailVerified=true \
  -s enabled=true \
  -s 'attributes.oidc_id=["acme-corp-admin-001"]'

/opt/keycloak/bin/kcadm.sh add-roles -r nico \
  --uusername tenant-admin@acme-corp.example \
  --rolename acme-corp:TENANT_ADMIN
```

Set the password as a separate step, leaving `--new-password` off so `kcadm` prompts for
it. Passing it as an argument would expose the Tenant's password in the shell history and
process list of a pod other operators can exec into:

```bash
/opt/keycloak/bin/kcadm.sh set-password -r nico \
  --username tenant-admin@acme-corp.example
```

When onboarding is scripted, set `KC_CLI_PASSWORD` to the new password for that one
command. `kcadm` does not read it from a heredoc or a pipe:

```bash
KC_CLI_PASSWORD="$(cat /path/to/tenant-password)" /opt/keycloak/bin/kcadm.sh set-password -r nico \
  --username tenant-admin@acme-corp.example
```

`set-password` sets a permanent password. Adding `--temporary` would leave an
`UPDATE_PASSWORD` required action and fail the same way.

Confirm the account is usable before handing it over. `requiredActions` has to be empty,
with `oidc_id` present, which also proves the policy change above took effect:

```bash
/opt/keycloak/bin/kcadm.sh get users -r nico \
  -q username=tenant-admin@acme-corp.example \
  --fields 'id,username,email,firstName,lastName,enabled,requiredActions,attributes(*)'
```

`kcadm` omits fields that are unset, so read this by what is missing: `email`,
`firstName`, `lastName`, and `oidc_id` under `attributes` all have to appear. Keep the
`(*)`: a bare `attributes` prints an empty object even when `oidc_id` is set. An empty
`requiredActions` does not on its own mean the account can authenticate.

Any value for `oidc_id` works as long as it is unique within the realm and stable for
the life of the user. Changing it later makes NICo treat the login as a new user.

The doubled `u` in `--uusername` is not a typo. `kcadm.sh add-roles` prefixes each
option with the target type, so `--uusername` names a user and `--cclientid` names a
client, while `set-password` in the previous command takes a plain `--username`.

Exit the pod shell when finished.

### How a Human User Signs In

There is no browser step. `nicocli` implements the OAuth password grant, the client
credentials grant, and refresh-token renewal, and has no authorization-code or device-code
flow, so Keycloak's login page is never shown. `nicocli login` collects the username and
password (prompting when they are not supplied) and exchanges them at the realm's token
endpoint directly. This requires `directAccessGrantsEnabled` on the client, which the
bundled `nico-rest` client has.

Two `nicocli` flag defaults do not match a `setup.sh` deployment and have to be overridden:
`--keycloak-realm` defaults to `nico-dev` and `--client-id` defaults to `nico-api`, both of
which are Kustomize dev values.

`--keycloak-url`, `--keycloak-realm`, and `--client-id` are global flags, so they go before
`login`. Only `--client-secret`, `--username`, and `--password` belong to the subcommand.
Putting a global flag after `login` fails with `flag provided but not defined`.

Put the client secret in a config file rather than in `--client-secret`, which would
record it in shell history and expose it in the process list. `nicocli` reads
`auth.oidc.client_secret` when the flag is absent and keeps the resulting token in the
same file. Give the Tenant a file of its own rather than reusing `~/.nico/config.yaml`,
for the reasons in [Pointing `nicocli` at the Tenant Org](#pointing-nicocli-at-the-tenant-org):

```bash
mkdir -p ~/.nico
install -m 600 /dev/null ~/.nico/acme-corp.yaml
cat > ~/.nico/acme-corp.yaml <<'EOF'
api:
  base: http://localhost:8388
  org: acme-corp
  name: nico
auth:
  oidc:
    client_secret: REPLACE_ME
EOF
```

`nicocli login` prompts for the password, so it never needs `--password` either:

```bash
nicocli --config ~/.nico/acme-corp.yaml \
  --keycloak-url http://keycloak.nico-rest:8082 \
  --keycloak-realm nico \
  --client-id nico-rest \
  login \
  --username tenant-admin@acme-corp.example
```

`--keycloak-url` decides where the token is minted, and the bundled Keycloak stamps `iss`
from the host the request arrives on, as described above. Any endpoint is fine as long as
the request still carries the `externalBaseURL` hostname, which is what makes the minted
`iss` match. With the in-cluster default that name does not resolve from a workstation, so
interactive sign-in from outside the cluster needs one of:

- Set `externalBaseURL` to an externally resolvable hostname and expose Keycloak through an
  ingress, restricted to the endpoints listed in
  [Authentication and Authorization](/rest-api-reference/authentication-and-authorization).
  This is the production answer.
- Or, for evaluation only, port-forward Keycloak and map the in-cluster name to `127.0.0.1`
  in `/etc/hosts`, then keep the in-cluster name in `--keycloak-url`. The `/etc/hosts` entry
  is what keeps the configured hostname on the request, so the issuer in the minted token
  still matches.

The Keycloak admin console is for realm administration, not for Tenant sign-in. Human
Tenants never need an account in it.

### Verify the Token Maps to the Org

Only Option A needs a token request here. An Option B user already minted one with
`nicocli login` in the previous section, so there is nothing to repeat for them. The
checks from the NICo call onward apply to both.

For Option A, request a token from inside the cluster. The request body carries the
client secret, so pass it to `curl` on stdin with `-K -` rather than in `-d`. In `-d` it
would appear in the pod spec, in Kubernetes audit records, and in your shell history.
Form-encode the secret as well, because a raw `&`, `=`, `+`, or `%` would otherwise
change the value that reaches Keycloak.

```bash
CLIENT_SECRET_FILE=/path/to/client-secret

TENANT_TOKEN=$(
  python3 -c '
import sys, urllib.parse
with open(sys.argv[1]) as f:
    secret = f.read().rstrip("\n")
body = urllib.parse.urlencode({
    "grant_type": "client_credentials",
    "client_id": "acme-corp-service",
    "client_secret": secret,
})
print("data = \"%s\"" % body)
' "$CLIENT_SECRET_FILE" \
  | kubectl run -i --rm --restart=Never --image=curlimages/curl "curl-tenant-$$" \
      -n nico-rest --quiet -- \
      -sf -K - "http://keycloak.nico-rest:8082/realms/nico/protocol/openid-connect/token" \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["access_token"])'
)
```

The secret reaches `curl` on stdin, so it never becomes a process argument. `curl` sets
`Content-Type: application/x-www-form-urlencoded` for `data` itself, and `data` implies
`POST`.

`helm-prereqs/keycloak/get-token.sh` does the same thing for the bundled `ncx-service`
client and is a working reference for the pattern.

Then confirm NICo resolves the identity, using a port-forward for the API call:

```bash
kubectl -n nico-rest port-forward svc/nico-rest-api 8388:8388 &

curl -sS "http://localhost:8388/v2/org/acme-corp/nico/user/current" \
  -H "Authorization: Bearer $TENANT_TOKEN"
```

For an Option B user, `nicocli --config ~/.nico/acme-corp.yaml user get` calls that same
endpoint with the token from `nicocli login`, so it answers the same question without a
port-forward. Without `--config` it reads the default file and checks whichever identity
that holds. Use the `curl` form when you want the raw response. `nicocli login` stores
the access token at `auth.oidc.token` in `~/.nico/acme-corp.yaml`, which is where to read
it from for `$TENANT_TOKEN`.

A `200` response means the issuer validated, a realm role parsed into org
`acme-corp`, and the user record exists. Decode the token payload if it does not, then
check that `realm_access.roles` contains `acme-corp:TENANT_ADMIN`:

JWT segments use the URL-safe base64 alphabet, which GNU `base64 --decode` rejects, so
decode the payload with Python rather than piping it through `base64`:

```bash
printf '%s' "$TENANT_TOKEN" | cut -d. -f2 | python3 -c '
import base64, json, sys
segment = sys.stdin.read().strip()
padded = segment + "=" * (-len(segment) % 4)
print(json.dumps(json.loads(base64.urlsafe_b64decode(padded)), indent=2))
'
```

## Completing the Setup in NICo

With the realm role in place, the remaining steps are the standard flow in
[Tenant Management](tenant_management.md). One point is specific to this path.

**The Tenant must call `nicocli tenant current` before accepting an invitation.** That
call creates the org's Tenant if it does not exist yet, and accepting fails with
`404 Org does not have tenant` until it does. A Provider can invite an org before that org
has a Tenant, which leaves the account's `tenantId` empty. Accepting fills it in with the
org's Tenant, so an invitation that predates the Tenant needs no extra step.

The order is:

1. Provider Admin creates the invitation. See
   [Creating the Link](tenant_management.md#creating-the-link).
2. Tenant Admin runs `nicocli tenant current` to create the Tenant and link the
   invitation.
3. Tenant Admin accepts, moving the account to `Ready`. See
   [Accepting the Invitation](tenant_management.md#accepting-the-invitation-tenant-side).
4. Provider Admin creates one Allocation per Site, which is what gives the Tenant
   capacity. Refer to [Assigning Resources with Allocations](tenant_management.md#assigning-resources-with-allocations).

### Pointing `nicocli` at the Tenant Org

Steps 2 and 3 are Tenant calls. Two settings decide which org `nicocli` acts as: the
token it sends, and the org in the request path, which comes from `api.org`. Both have to
name the Tenant org. `nicocli login` sets the token and leaves `api.org` as it is.

A token's orgs come from the `<orgName>:<ROLE>` realm roles of the identity that requested
it. A token carrying only the Provider org cannot accept a Tenant's invitation, so log in
as the Tenant's own identity.

Keep that login in a config file of its own. `login` writes to `auth.oidc` in the file it
uses, so in a shared file it would replace the Provider's credentials. A Provider token in
`auth.token` also outranks `auth.oidc.token`, so in a shared file it would still be the
one sent.

A human user signs in as shown above. A client credentials client stores its secret in
its file the same way. With `username` unset, `login` uses the client credentials grant:

```bash
mkdir -p ~/.nico
install -m 600 /dev/null ~/.nico/acme-corp.yaml
cat > ~/.nico/acme-corp.yaml <<'EOF'
api:
  base: http://localhost:8388
  org: acme-corp
  name: nico
auth:
  oidc:
    client_secret: REPLACE_ME
EOF

nicocli --config ~/.nico/acme-corp.yaml \
  --keycloak-url http://keycloak.nico-rest:8082 \
  --keycloak-realm nico \
  --client-id acme-corp-service \
  login
```

The Tenant's file sets `api.org` to `acme-corp`, so steps 2 and 3 run as the Tenant:

```bash
nicocli --config ~/.nico/acme-corp.yaml tenant current
nicocli --config ~/.nico/acme-corp.yaml tenant-account update --data '{}' <account-id>
```

`--org acme-corp` overrides `api.org` for a single command. Step 4 runs with the
Provider's file, which the Tenant's login does not change. If either Tenant call returns
an error, [Troubleshooting](#troubleshooting) lists what each one means.

## Granting the Privileged Tenant Capability

Nothing about `targetedInstanceCreation` is Keycloak-specific. It is not a realm role and
it has no claim: a Provider Admin grants it on the Tenant Account after the Tenant
accepts, using `siteCapabilities`.

```bash
nicocli tenant-account update \
  --data '{"siteCapabilities":[{"siteIds":[],"targetedInstanceCreation":true}]}' \
  <account-id>
```

See [Granting Targeted Instance Creation](tenant_management.md#granting-targeted-instance-creation)
for the payload rules, the per-Site override behavior, how the effective value resolves,
plus how to read the current value.

The distinction worth keeping straight on this page is that Keycloak decides **who the
caller is and which org they act in**, while the Tenant Account decides **what that org is
allowed to do**. A realm role of `acme-corp:TENANT_ADMIN` makes someone a Tenant Admin for
`acme-corp`; it does not make them privileged. Adding a role such as
`acme-corp:PROVIDER_ADMIN` does not grant the capability either. It authorizes Provider
operations for `acme-corp`, and it does not create an Infrastructure Provider.
`nicocli infrastructure-provider current` creates the Infrastructure Provider.

## Setting a Tenant's Token Lifetime

Keycloak, not NICo, decides how long a token is valid. NICo validates the token each
request carries and does not configure its lifetime, so changing how long a Tenant's
tokens last is a Keycloak change. Keycloak applies the realm's Access Token Lifespan to
every client unless the client overrides it. The bundled `nico` realm sets no lifespan of
its own, so its tokens last the Keycloak default of 5 minutes (300 seconds). The bundled
`ncx-service` client is an example of an override: `realm-configmap.yaml` sets its
`access.token.lifespan` to `1800`.

<Note title="Not using Keycloak">
This section applies only to deployments that use the `keycloak` authentication mode.
When NICo is configured with `issuers` for another identity provider, NICo cannot change
token lifetimes. Set the access-token lifetime in that provider and follow its
documentation. For the NICo side of that setup, which covers issuers, audiences, and
claim mapping, see
[Authentication and Authorization](/rest-api-reference/authentication-and-authorization).
</Note>

### Choose the Scope of the Change

Keycloak sets a token lifespan for the whole realm or for one client. It has no per-user
or per-role setting. A Tenant therefore needs a client of its own before its lifetime can
differ from other Tenants. Changing the realm, or a client that other Tenants share,
changes the lifetime for all of them.

| Tenant identity | Client to change |
|-----------------|------------------|
| Automation using client credentials | The Tenant's own client, such as `acme-corp-service` from [Onboarding a Tenant Org](#create-the-tenants-identity). Go to [Extend a Client Credentials Client](#extend-a-client-credentials-client) |
| Human users signing in with `nicocli` | A dedicated client for the Tenant. The sign-in example in this guide uses the shared `nico-rest` client, which the other Tenants use too, so do not change it. Go to [Create a Dedicated Client for Human Users](#create-a-dedicated-client-for-human-users) |

The examples use Tenant `acme-corp` and realm `nico`. Lifetimes are in seconds: `900` is
15 minutes, `1800` is 30 minutes, and `3600` is 1 hour.

<Warning title="Longer lifetimes widen the exposure window">
A token stays valid until it expires, and changing a client's setting does not revoke
tokens already issued. A longer lifetime lengthens the time a leaked token can be used.
Choose the shortest lifetime that fits the Tenant's workload.
</Warning>

### Check the Current Values

Open an admin session as described in [Opening an Admin Session](#opening-an-admin-session).
Read the realm's lifetimes and note them, because the session values limit what a client
can extend later in this section:

```bash
/opt/keycloak/bin/kcadm.sh get realms/nico \
  --fields accessTokenLifespan,ssoSessionIdleTimeout,ssoSessionMaxLifespan
```

An unmodified realm reports Keycloak's defaults: `accessTokenLifespan` of `300`,
`ssoSessionIdleTimeout` of `1800`, and `ssoSessionMaxLifespan` of `36000`.

### Extend a Client Credentials Client

1. Find the client's internal ID. Keycloak addresses a client by UUID, not by `clientId`.
   The command prints exactly one UUID:

   ```bash
   CLIENT_ID=acme-corp-service
   CLIENT_UUID=$(/opt/keycloak/bin/kcadm.sh get clients -r nico \
     -q clientId="$CLIENT_ID" --fields id --format csv --noquotes)
   echo "$CLIENT_UUID"
   ```

   If it prints nothing, the client does not exist in the `nico` realm. See
   [Troubleshooting](#troubleshooting).

2. Set the access-token lifespan on the client. `kcadm.sh update` merges the value into
   the client and leaves its other settings and attributes in place:

   ```bash
   TOKEN_LIFETIME_SECONDS=1800

   /opt/keycloak/bin/kcadm.sh update "clients/$CLIENT_UUID" -r nico \
     -s "attributes.\"access.token.lifespan\"=$TOKEN_LIFETIME_SECONDS"
   ```

3. Confirm Keycloak stored it:

   ```bash
   /opt/keycloak/bin/kcadm.sh get "clients/$CLIENT_UUID" -r nico \
     --fields 'clientId,attributes(*)'
   ```

   The output contains `"access.token.lifespan" : "1800"`. Keep the `(*)`: a bare
   `--fields attributes` prints an empty `attributes` object even when the value is set.

4. Exit the pod shell, then request a **new** token and read `expires_in`. Tokens issued
   before the change keep their original expiration. As in
   [Verify the Token Maps to the Org](#verify-the-token-maps-to-the-org), the request goes
   through a pod inside the cluster, and the secret travels on stdin so it never becomes a
   process argument. Let `curl` form-encode the secret from stdin so this works for
   both Keycloak-generated and custom secrets.

   ```bash
   CLIENT_SECRET_FILE=/path/to/client-secret

   printf '%s' "$(cat "$CLIENT_SECRET_FILE")" \
     | kubectl run -i --rm --restart=Never --image=curlimages/curl "curl-lifetime-$$" \
         -n nico-rest --quiet -- \
         -fsS --data 'grant_type=client_credentials' \
         --data 'client_id=acme-corp-service' --data-urlencode 'client_secret@-' \
         "http://keycloak.nico-rest:8082/realms/nico/protocol/openid-connect/token" \
     | python3 -c 'import json, sys; print(json.load(sys.stdin)["expires_in"])'
   ```

   A newly issued token reports a lifetime of about `1800` seconds.

Repeat the steps for each client the Tenant uses. A Tenant that has both an automation
client and a human client needs the change on both.

### Create a Dedicated Client for Human Users

A human user signs in with the password grant, so the client needs `directAccessGrantsEnabled`
and a client secret. It also needs the `oidc_id` mapper that the bundled `nico-rest` client
carries, which new clients do not inherit. Without it, the user's first request fails with
`401 Failed to retrieve or create user record, DB error`. Client credentials clients do not
need the mapper, because NICo keys a service account on the token's `sub` claim instead.

Users keep the realm roles they already hold, such as `acme-corp:TENANT_ADMIN`.
This example uses **Full scope allowed**, so the token can also include roles the
user holds in other organizations. The client controls the token lifetime. NICo
uses the realm roles to authorize requests.

1. Open an admin session and create the client with the lifetime already set. Keycloak
   generates the client secret, and `-i` prints the new client's UUID:

   ```bash
   TOKEN_LIFETIME_SECONDS=1800

   CLIENT_UUID=$(/opt/keycloak/bin/kcadm.sh create clients -r nico -i \
     -s clientId=acme-corp-cli \
     -s enabled=true \
     -s publicClient=false \
     -s directAccessGrantsEnabled=true \
     -s standardFlowEnabled=false \
     -s serviceAccountsEnabled=false \
     -s "attributes.\"access.token.lifespan\"=$TOKEN_LIFETIME_SECONDS")
   echo "$CLIENT_UUID"
   ```

   To extend an existing dedicated client, find its UUID and run the `update`
   command from the previous procedure. If the client already has the `oidc_id`
   mapper described below, continue to the sign-in steps.

2. Add the `oidc_id` mapper to the client:

   ```bash
   /opt/keycloak/bin/kcadm.sh create "clients/$CLIENT_UUID/protocol-mappers/models" -r nico \
     -s name=oidc_id \
     -s protocol=openid-connect \
     -s protocolMapper=oidc-usermodel-attribute-mapper \
     -s consentRequired=false \
     -s 'config."user.attribute"=oidc_id' \
     -s 'config."claim.name"=oidc_id' \
     -s 'config."jsonType.label"=String' \
     -s 'config."id.token.claim"=true' \
     -s 'config."access.token.claim"=true' \
     -s 'config."userinfo.token.claim"=true'
   ```

   Each user also needs a unique `oidc_id` attribute, as set in
   [Create the Tenant's Identity](#create-the-tenants-identity).

3. Read the generated secret and store it as `auth.oidc.client_secret` in the Tenant's
   `nicocli` config file, the same way as the earlier sign-in example. The value prints to
   this terminal only:

   ```bash
   /opt/keycloak/bin/kcadm.sh get "clients/$CLIENT_UUID/client-secret" -r nico \
     --fields value --format csv --noquotes
   ```

   Exit the pod shell afterward.

4. Sign in with the new client. `--client-id` is a global flag, so it goes before `login`.
   Placing it after `login` fails with `flag provided but not defined`:

   ```bash
   nicocli --config ~/.nico/acme-corp.yaml \
     --keycloak-url http://keycloak.nico-rest:8082 \
     --keycloak-realm nico \
     --client-id acme-corp-cli \
     login \
     --username tenant-admin@acme-corp.example
   ```

   Successful sign-in saves `auth.oidc.client_id` in the Tenant's config file. If
   the Keycloak hostname is unreachable from your workstation, follow
   [the earlier sign-in setup](#how-a-human-user-signs-in).

5. Check the lifetime of the token `nicocli` stored. `exp` minus `iat` equals the
   issued lifetime in seconds, which Keycloak can shorten to fit the remaining
   session time. The command reads `auth.oidc.token` from the Tenant config file.
   JWT segments use the URL-safe base64 alphabet, so `tr` converts it and `awk`
   restores the padding before decoding:

   ```bash
   TENANT_TOKEN=$(awk '$1 == "token:" {print $2}' ~/.nico/acme-corp.yaml)

   printf '%s' "$TENANT_TOKEN" \
     | cut -d. -f2 \
     | tr '_-' '/+' \
     | awk '{ while (length($0) % 4) $0 = $0 "="; print }' \
     | base64 --decode \
     | grep -oE '"(iat|exp)":[0-9]+'
   ```

   Confirm the Tenant can use the token with `nicocli --config ~/.nico/acme-corp.yaml user get`.

### Keep Users Signed In Longer

Access-token lifetime and login-session lifetime are separate settings. The
`nicocli` TUI can refresh a saved OIDC token while the Keycloak session is valid.
If a standalone command returns `401` because its saved access token expired, repeat
[the tenant sign-in command](#create-a-dedicated-client-for-human-users) with
`login --username`, then retry. If the TUI cannot refresh, exit it, repeat the sign-in
command, and reopen the TUI to load the new token.

| Client attribute              | Controls |
|:------------------------------|:---------|
| `access.token.lifespan`       | Lifetime of each access token |
| `client.session.idle.timeout` | How long the session can remain idle between refreshes |
| `client.session.max.lifespan` | Maximum session duration, even when refreshes continue |

With no per-client override, Keycloak uses any realm-wide client timeouts, or the
realm SSO timeouts if no realm-wide client values are set. A client override cannot
exceed the realm's SSO timeouts. Keycloak rejects a `client.session.idle.timeout` above
`ssoSessionIdleTimeout` with `Client session idle timeout cannot exceed realm SSO session
idle timeout`. It rejects a `client.session.max.lifespan` above `ssoSessionMaxLifespan`
with `Client session max lifespan cannot exceed realm SSO session max lifespan`. Check
[the realm settings](#check-the-current-values) before extending a client override.
Extending the realm's session affects every client in the realm.

[Open an admin session](#opening-an-admin-session) again and look up the client's UUID in
the new pod shell. In this example, the client already has a shorter idle override,
and the realm's idle timeout is at least 1800 seconds:

```bash
CLIENT_ID=acme-corp-cli
CLIENT_UUID=$(/opt/keycloak/bin/kcadm.sh get clients -r nico \
  -q clientId="$CLIENT_ID" --fields id --format csv --noquotes)
if [ -n "$CLIENT_UUID" ]; then
  /opt/keycloak/bin/kcadm.sh update "clients/$CLIENT_UUID" -r nico \
    -s 'attributes."client.session.idle.timeout"=1800'
else
  printf 'Client %s was not found in the nico realm.\n' "$CLIENT_ID" >&2
fi
```

Session settings determine whether refresh succeeds. The remaining maximum session
time can also cap the lifetime of a newly issued access token. Changing these settings
leaves tokens already issued valid until their expiration.

By default, Keycloak issues no refresh token for client credentials. The application
requests a new token with its client credentials after the current one expires.

### Record the Settings for Future Installs

Keycloak stores live client updates in its database, and they survive pod restarts.
For a fresh bundled realm, include the client and its settings in
`helm-prereqs/keycloak/realm-configmap.yaml`. Editing this file changes the
provisioning baseline. Continue to use the Admin CLI to update an existing realm.

For example, add these attributes to the client definition:

```json
"attributes": {
  "access.token.lifespan": "1800",
  "client.session.idle.timeout": "1800"
}
```

## Making Realm Changes Permanent

Changes made with `kcadm.sh` or the admin console live in Keycloak's database. They
survive pod restarts, but they are not represented in your configuration, so a rebuilt
realm loses them.

The bundled Keycloak imports `helm-prereqs/keycloak/realm-configmap.yaml` with
`--import-realm`, which imports only a realm that does not already exist. **Editing that
file and re-running `setup.sh` does not change an existing realm.** The one exception is
the client scope step that `setup.sh` runs after the rollout, which assigns the
`service_account` and `kc-admin-api` client scopes in an existing realm. See
[Bundled Keycloak Major Version Upgrade](../manuals/upgrade.md#bundled-keycloak-major-version-upgrade).
To fold a Tenant org
into the reproducible baseline, add its roles and identities to the file and re-import
from a clean state:

```bash
helm-prereqs/keycloak/clean.sh
helm-prereqs/keycloak/setup.sh
```

`clean.sh` drops the `keycloak` database and also deletes the `keycloak-client-secret`
Secret, which the `nico-rest-common` sub-chart owns, so the API cannot mount its secret
until the chart is reapplied. Re-run the upgrade with the same values and image
coordinates the install used, then restart the API so it re-reads the signing keys from
the rebuilt realm:

```bash
helm upgrade --install nico-rest helm/rest/nico-rest \
  --namespace nico-rest \
  -f helm-prereqs/values/nico-rest.yaml \
  --set global.image.repository="$NICO_IMAGE_REGISTRY" \
  --set global.image.tag="$NICO_REST_IMAGE_TAG"

kubectl -n nico-rest rollout status deployment/nico-rest-api --timeout=120s
kubectl -n nico-rest rollout restart deployment/nico-rest-api
```

Restarting the API while Keycloak is unavailable leaves it running with Keycloak
authentication inactive, so confirm Keycloak is ready first.

## Troubleshooting

| Symptom | Cause | Resolution |
|---------|-------|-----------|
| `401 Invalid authorization token in request` | Token `iss` is not `<externalBaseURL>/realms/<realm>`. Usually a token fetched over a port-forward, where Keycloak stamped the forwarded hostname instead | Decode the payload and compare `iss` with the configured issuer, then fetch the token from a host that produces a matching value |
| `nicocli login` fails with `authentication failed (HTTP 400, invalid_grant)` | `nicocli` intentionally omits the token endpoint's `error_description`, which can echo credentials. A Keycloak `LOGIN_ERROR` event with `error=resolve_required_actions` usually means `email`, `firstName`, or `lastName` is unset, all three of which Keycloak's default user profile requires. Any one of them is enough to cause it. A wrong username or password fails with the same message, because Keycloak answers both with HTTP `400` and `invalid_grant`. The validation runs at authentication time, so `requiredActions` is empty and the Admin UI shows nothing wrong. A temporary password can also require account setup through an `UPDATE_PASSWORD` action that *is* recorded | Check recent login events with `kubectl -n nico-rest logs -l app=keycloak -c keycloak --since=10m` and find the `LOGIN_ERROR` for the failed login. `error=invalid_user_credentials` points to the username or password; `error=resolve_required_actions` points to account setup. For account setup, read the affected account with `kcadm.sh get users -r nico -q 'username=<affected-username>' -q exact=true --fields id,username,email,firstName,lastName,requiredActions`, replacing `<affected-username>` with the username used for the failed login. Confirm the returned username, then check whether `email`, `firstName`, or `lastName` is absent; `kcadm` omits unset fields. `emailVerified: true` does not mean `email` is set. Fill them in with `kcadm.sh update users/<id> -r nico`, using the returned ID and checking `kcadm.sh get users/profile -r nico` for customized required fields. Clear `requiredActions` only if it is non-empty |
| `401 Failed to retrieve or create user record, DB error` on a human user's first request, with a valid token | The `oidc_id` claim is empty because the attribute was discarded, and NICo rejects an empty user key rather than creating a row. Keycloak defaults `unmanagedAttributePolicy` to `DISABLED` | Set the policy to `ADMIN_EDIT`, re-set `oidc_id` on the user, then decode the token and confirm the claim is present |
| `401 invalid_client` from a token request | The client does not exist in the realm, or its secret differs | List what exists with `kcadm.sh get clients -r nico --fields clientId`, then create the Tenant's identity if it is missing |
| `403 Requested organization not found in token claims` | The token holds no role for the `{org}` in the request path. Either a case mismatch, or the token belongs to an identity with no role in that org | Use the lowercase org name in the path and in `api.org`, and log in as an identity holding a role in that org. See [Pointing `nicocli` at the Tenant Org](#pointing-nicocli-at-the-tenant-org) |
| `403 User does not have any roles assigned` | No realm role parsed into an org. Usually a role name without exactly one colon | Check `realm_access.roles` in the decoded token |
| `403 User does not have Tenant Admin role with org` | The token holds a role in the requested org, but not `TENANT_ADMIN`. For example, a Tenant call sent to the Provider org by an identity holding `PROVIDER_ADMIN` there | Send Tenant calls to the Tenant org with `api.org` or `--org`. If they already go there, assign `<tenantOrg>:TENANT_ADMIN` and retry after the one-minute cache expires |
| `404 Org does not have tenant` when accepting | `nicocli tenant current` has not been run for the Tenant org | Run it, then accept |
| `400 Tenant in org does not match tenant in TenantAccount` when accepting | The accept went to an org other than the one invited, and the identity holds `TENANT_ADMIN` there too, such as the Provider org | Accept from the Tenant's config file, or pass `--org <tenantOrg>`. See [Pointing `nicocli` at the Tenant Org](#pointing-nicocli-at-the-tenant-org) |
| `400 Tenant Account status is not Invited` | The account is already `Ready` | No action needed, the invitation was already accepted |
| A role added in Keycloak has no effect | Org data cached on the user record | Retry after one minute |
| Realm edits to `realm-configmap.yaml` do not appear | `--import-realm` skips an existing realm | Apply with `kcadm.sh`, or re-import from clean |
| A new token reports a shorter lifetime than configured | The request used another client, the override is missing, or the remaining maximum session is shorter | Check `azp` in the token to confirm the client. Check `access.token.lifespan` and the effective session maximum. See [Setting a Tenant's Token Lifetime](#setting-a-tenants-token-lifetime) |
| The `nicocli` TUI cannot refresh the access token | The client or realm SSO session might have ended | Check the session timeouts. If sign-in is required, exit the TUI, run the tenant sign-in command with `login --username`, and reopen the TUI. See [Keep Users Signed In Longer](#keep-users-signed-in-longer) |

## Related Documentation

- [Tenant Management](tenant_management.md), the NICo-side Day 1 workflow with `nicocli`
- [Authentication and Authorization](/rest-api-reference/authentication-and-authorization),
  the Day 0 auth configuration reference for both the `keycloak` and `issuers` modes
- [Organization & Permissions](org-permissions.md), the role model and what each role grants
- [Quick Start Guide](../getting-started/quick-start.md), deployment and token acquisition
  for the bundled realm
- [Reference Installation](../getting-started/installation-options/reference-install.md),
  deployment-side authentication wiring including the `issuers` alternative
