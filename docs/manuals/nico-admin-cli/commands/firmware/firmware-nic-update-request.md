# `nico-admin-cli firmware nic update request`

*[Hardware commands](../../hardware.md) › [firmware](./firmware.md) › [nic](./firmware-nic.md) › [update](./firmware-nic-update.md) › **request***

## NAME

nico-admin-cli-firmware-nic-update-request - Queue an idle host for its
configured NIC firmware

## SYNOPSIS

```text
nico-admin-cli firmware nic update request <HOST>
```

## DESCRIPTION

Queue an unassigned, allocatable Ready host for its configured NIC
firmware. Core must enable NIC firmware updates. Conflicting maintenance
prevents a new request. The host stays allocatable while pending. If
allocation wins, Core withdraws the request. The update manager resolves
the configured selection at admission and applies the same qualification
and capacity limits as for automatic updates. The manager clears the
request when the firmware is current or no selection applies. Core's
internal RBAC requires an admin CLI operator identity (ForgeAdminCLI).
Upgrade all Core replicas before using this command. Older replicas can
return UNIMPLEMENTED or PERMISSION_DENIED.

Repeating an eligible pending request keeps its original initiator,
timestamps and preparation. Once maintenance starts, this command cannot
retarget it. The response shows the saved request. Use firmware nic
update status on the same Core endpoint to follow it, including after a
timeout. See firmware nic update --help for the client and server
deadlines.

Put --format ascii-table (default), csv, json, or yaml and --output PATH
before firmware. Output defaults to stdout. --output creates a new file
before the request, even if the request fails. An existing path stops
the command before it sends the request.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<HOST>`

Stable or predicted host machine ID

## Examples

```sh
nico-admin-cli firmware nic update request fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
