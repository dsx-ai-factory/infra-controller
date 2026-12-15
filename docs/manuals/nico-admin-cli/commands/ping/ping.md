# `nico-admin-cli ping`

*[Admin commands](../../admin.md) › **ping***

## NAME

nico-admin-cli-ping - Query the Version gRPC endpoint repeatedly
printing how long it took and any failures.

## SYNOPSIS

```text
nico-admin-cli ping [-i|--interval]
[-h|--help]
```

## DESCRIPTION

Query the Version gRPC endpoint repeatedly printing how long it took and
any failures.

## OPTIONS

`-i, --interval <INTERVAL> [default: 1.0]`

Wait interval seconds between sending each request. Real number allowed
with dot as a decimal separator.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli ping
nico-admin-cli ping --interval 0.5
```

---

**Related:** [Admin commands](../../admin.md) · [CLI reference index](../../README.md)
