# `nico-admin-cli tpm-ca`

*[Hardware commands](../../hardware.md) › **tpm-ca***

## NAME

nico-admin-cli-tpm-ca - Manage TPM CA certificates

## SYNOPSIS

```text
nico-admin-cli tpm-ca [-h|--help] <subcommands>
```

## DESCRIPTION

Manage TPM CA certificates

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./tpm-ca-show.md) | Show all TPM CA certificates |
| [`delete`](./tpm-ca-delete.md) | Delete TPM CA certificate with a given id |
| [`add`](./tpm-ca-add.md) | Add TPM CA certificate encoded in DER/CER/PEM format in a given file |
| [`show-unmatched-ek`](./tpm-ca-show-unmatched-ek.md) | Show TPM EK certificates for which there is no CA match |
| [`add-bulk`](./tpm-ca-add-bulk.md) | Add all certificates in a dir as CA certificates |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
