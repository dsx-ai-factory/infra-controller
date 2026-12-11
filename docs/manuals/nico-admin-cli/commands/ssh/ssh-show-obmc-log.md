# `nico-admin-cli ssh show-obmc-log`

*[Admin commands](../../admin.md) › [ssh](./ssh.md) › **show-obmc-log***

## NAME

nico-admin-cli-ssh-show-obmc-log - Show the DPU's BMC's OBMC log

## SYNOPSIS

```text
nico-admin-cli ssh show-obmc-log [-h|--help]
<BMC_IP_ADDRESS> <BMC_USERNAME> <BMC_PASSWORD>
```

## DESCRIPTION

Show the DPU's BMC's OBMC log

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<BMC_IP_ADDRESS>`

BMC IP Address

`<BMC_USERNAME>`

BMC Username

`<BMC_PASSWORD>`

BMC Password

## Examples

```sh
nico-admin-cli ssh show-obmc-log 192.0.2.10:22 admin mypassword
```

---

**Related:** [Admin commands](../../admin.md) · [CLI reference index](../../README.md)
