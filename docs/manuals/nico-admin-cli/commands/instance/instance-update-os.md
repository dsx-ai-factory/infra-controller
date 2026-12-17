# `nico-admin-cli instance update-os`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **update-os***

## NAME

nico-admin-cli-instance-update-os - Update instance OS

## SYNOPSIS

```text
nico-admin-cli instance update-os <-i|--instance>
<--os> [-h|--help]
```

## DESCRIPTION

Update instance OS

## OPTIONS

`-i, --instance <INSTANCE>`

`--os <OS_JSON>`

OS definition in JSON format

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance update-os --instance 12345678-1234-5678-90ab-cdef01234567 --os '{"os_image_id":"abcdef01-2345-6789-abcd-ef0123456789"}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
