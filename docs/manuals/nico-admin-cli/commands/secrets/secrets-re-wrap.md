# `nico-admin-cli secrets re-wrap`

*[Admin commands](../../admin.md) › [secrets](./secrets.md) › **re-wrap***

## NAME

nico-admin-cli-secrets-re-wrap - Re-wrap secret DEKs to use the
currently active KEK per routing config

## SYNOPSIS

```text
nico-admin-cli secrets re-wrap [--batch-size]
[-h|--help]
```

## DESCRIPTION

Re-wrap secret DEKs to use the currently active KEK per routing config

## OPTIONS

`--batch-size <BATCH_SIZE>`

Rows scanned per batch during the walk. The server applies its own
default and limits.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli secrets re-wrap
nico-admin-cli secrets re-wrap --batch-size 25
```

---

**Related:** [Admin commands](../../admin.md) · [CLI reference index](../../README.md)
