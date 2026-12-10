# `nico-admin-cli vpc routing-state`

*[Network commands](../../network.md) › [vpc](./vpc.md) › **routing-state***

## NAME

nico-admin-cli-vpc-routing-state - Inspect the VPC's persisted routing
profile and VNI allocations

## SYNOPSIS

```text
nico-admin-cli vpc routing-state [-h|--help] <ID>
```

## DESCRIPTION

Inspect the VPC's persisted routing profile, observed version, active
VNI, and retained allocation. Each RPC attempt uses the client request
timeout (300 seconds by default, configurable with
FORGE_CLIENT_REQUEST_TIMEOUT_SECS), including connection setup and
response reads. This is not the effective routing profile or evidence of
DPU/fabric convergence; site-global VNI overrides are not reflected
here.

Use --format ascii-table (default), json, or yaml and --output PATH
before vpc. CSV output is unsupported.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<ID>`

VPC ID to inspect

## Examples

```sh
nico-admin-cli vpc routing-state 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli --format json --output ./routing-state.json vpc routing-state 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
