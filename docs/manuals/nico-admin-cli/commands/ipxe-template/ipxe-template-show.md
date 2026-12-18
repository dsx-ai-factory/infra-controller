# `nico-admin-cli ipxe-template show`

*[Tenant commands](../../tenant.md) › [ipxe-template](./ipxe-template.md) › **show***

## NAME

nico-admin-cli-ipxe-template-show - Show iPXE templates (all, or one by
ID).

## SYNOPSIS

```text
nico-admin-cli ipxe-template show [-h|--help] [ID]
```

## DESCRIPTION

Show iPXE templates (all, or one by ID).

For the relationship between templates, Operating System definitions,
Sites, and Instances, see
[Templated iPXE Operating Systems](../../../../configuration/templated-ipxe-operating-systems.md).

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

Template ID (UUID); omit to list all.

## Examples

```sh
nico-admin-cli ipxe-template show
nico-admin-cli ipxe-template show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
