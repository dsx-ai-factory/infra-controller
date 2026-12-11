# `nico-admin-cli credential delete-ufm`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **delete-ufm***

## NAME

nico-admin-cli-credential-delete-ufm - Delete UFM credential

## SYNOPSIS

```text
nico-admin-cli credential delete-ufm <--url>
[-h|--help]
```

## DESCRIPTION

Remove the default fabric's UFM credential, including its earlier
versions, from the configured writer backend.

## OPTIONS

`--url <URL>`

The UFM URL. It must be a valid URL, but it does not select what is
deleted: the command always removes the default fabric's UFM credential.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential delete-ufm --url https://192.0.2.10
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
