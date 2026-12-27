# `nico-admin-cli instance release`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **release***

## NAME

nico-admin-cli-instance-release - De-allocate instance

## SYNOPSIS

```text
nico-admin-cli instance release [-i|--instance]
[-m|--machine] [--label-key] [--label-value]
[-h|--help]
```

## DESCRIPTION

De-allocate instance

## OPTIONS

`-i, --instance <INSTANCE>`

`-m, --machine <MACHINE>`

`--label-key <LABEL_KEY>`

The key of label instance to query

`--label-value <LABEL_VALUE>`

The value of label instance to query

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance release --instance 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli instance release --machine fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0
nico-admin-cli instance release --label-key role --label-value training
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
