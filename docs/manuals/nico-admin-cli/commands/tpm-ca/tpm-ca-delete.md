# `nico-admin-cli tpm-ca delete`

*[Hardware commands](../../hardware.md) › [tpm-ca](./tpm-ca.md) › **delete***

## NAME

nico-admin-cli-tpm-ca-delete - Delete TPM CA certificate with a given id

## SYNOPSIS

```text
nico-admin-cli tpm-ca delete <-c|--ca-id>
[-h|--help]
```

## DESCRIPTION

Delete TPM CA certificate with a given id

## OPTIONS

`-c, --ca-id <CA_ID>`

TPM CA id obtained from the show command

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli tpm-ca delete --ca-id 42
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
