# `nico-admin-cli tpm-ca add-bulk`

*[Hardware commands](../../hardware.md) › [tpm-ca](./tpm-ca.md) › **add-bulk***

## NAME

nico-admin-cli-tpm-ca-add-bulk - Add all certificates in a dir as CA
certificates

## SYNOPSIS

```text
nico-admin-cli tpm-ca add-bulk <-d|--dirname>
[-h|--help]
```

## DESCRIPTION

Add all certificates in a dir as CA certificates

## OPTIONS

`-d, --dirname <DIRNAME>`

Directory path containing all CA certs

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli tpm-ca add-bulk --dirname /path/to/tpm-ca-certs/
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
