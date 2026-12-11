# `nico-admin-cli bmc-machine create-bmc-user`

*[Hardware commands](../../hardware.md) › [bmc-machine](./bmc-machine.md) › **create-bmc-user***

## NAME

nico-admin-cli-bmc-machine-create-bmc-user

## SYNOPSIS

```text
nico-admin-cli bmc-machine create-bmc-user
[-i|--ip-address] [--mac-address]
[-m|--machine] <-u|--username>
<-p|--password> [-r|--role-id]
[-h|--help]
```

## DESCRIPTION

## OPTIONS

`-i, --ip-address <IP_ADDRESS>`

IP of the BMC where we want to create a new user

`--mac-address <MAC_ADDRESS>`

MAC of the BMC where we want to create a new user

`-m, --machine <MACHINE>`

ID of the machine where we want to create a new user

`-u, --username <USERNAME>`

Username of new BMC account

`-p, --password <PASSWORD>`

Password of new BMC account

`-r, --role-id <ROLE_ID>`

Role of new BMC account (default: administrator)

*Possible values:*

> - administrator
>
> - operator
>
> - readonly
>
> - noaccess

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli bmc-machine create-bmc-user --machine 12345678-1234-5678-90ab-cdef01234567 --username admin --password mynewpassword
nico-admin-cli bmc-machine create-bmc-user --ip-address 192.0.2.20 --username admin --password mynewpassword
nico-admin-cli bmc-machine create-bmc-user --mac-address 00:11:22:33:44:55 --username admin --password mynewpassword
nico-admin-cli bmc-machine create-bmc-user --machine 12345678-1234-5678-90ab-cdef01234567 --username admin --password mynewpassword --role-id readonly
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
