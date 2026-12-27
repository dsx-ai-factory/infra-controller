# `nico-admin-cli tpm-ca add`

*[Hardware commands](../../hardware.md) › [tpm-ca](./tpm-ca.md) › **add***

## NAME

nico-admin-cli-tpm-ca-add - Add TPM CA certificate encoded in
DER/CER/PEM format in a given file

## SYNOPSIS

```text
nico-admin-cli tpm-ca add <-f|--filename>
[-h|--help]
```

## DESCRIPTION

Add TPM CA certificate encoded in DER/CER/PEM format in a given file

## OPTIONS

`-f, --filename <FILENAME>`

File name containing certificate in DER format

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli tpm-ca add --filename /path/to/tpm-ca.der
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
