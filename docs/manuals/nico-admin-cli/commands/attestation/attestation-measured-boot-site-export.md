# `nico-admin-cli attestation measured-boot site export`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [site](./attestation-measured-boot-site.md) › **export***

## NAME

nico-admin-cli-attestation-measured-boot-site-export - Export a site to
an export file.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot site export [--path]
[-h|--help]
```

## DESCRIPTION

Export a site to an export file.

## OPTIONS

`--path <PATH>`

An optional path to write the file to.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot site export
nico-admin-cli attestation measured-boot site export --path ./site.json
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
