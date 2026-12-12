# `nico-admin-cli extension-service update`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **update***

## NAME

nico-admin-cli-extension-service-update - Update an extension service

## SYNOPSIS

```text
nico-admin-cli extension-service update <-i|--id>
[--service-vpc-family] [--clear-service-vpc]
[-n|--name] [--description] <-d|--data>
[--registry-url] [-u|--username]
[-p|--password] [--if-version-ctr-match]
[--observability] [-h|--help]
```

## DESCRIPTION

Update an extension service

## OPTIONS

`-i, --id <SERVICE_ID>`

The extension service ID to update

`--service-vpc-family <SERVICE_VPC_FAMILY>`

Submit the complete service interface requirement for a demand-driven
DPF Helm chart. Pass the stored family to keep it. Changing the family
requires that no active or terminating attachment references the
registration. Use either this option or --clear-service-vpc. Omit both
to read and resubmit the stored requirement. An accepted Helm definition
update with an IPv4 or IPv6 requirement reconciles asynchronously
through DPF. Changing to a family disabled on every supported deployment
retires the prior DPUService and waits in Updating until the family is
enabled. Use extension-service show to check the Lifecycle Reason.

*Possible values:*

> - ipv4: IPv4 service interface
>
> - ipv6: IPv6 service interface

`--clear-service-vpc`

Remove the service interface requirement from a Ready Helm registration
with no active or terminating attachments. Requires the complete chart
definition in --data.

`-n, --name <SERVICE_NAME>`

New extension service name (optional)

`--description <DESCRIPTION>`

New extension service description (optional)

`-d, --data <DATA>`

Complete desired service definition. For a metadata-only update, pass
--data '' with --name or --description, keep the existing family, and
omit credential and observability flags. A Helm definition update
requires the registration to be Ready and the data to keep the
registration's existing serviceID. Core updates version V1 in place.
Core rejects a Helm definition update when the parsed chart data and
family requirement are both unchanged.

`--registry-url <REGISTRY_URL>`

New registry URL for the service credential (optional)

`-u, --username <USERNAME>`

New username for the service credential (optional)

`-p, --password <PASSWORD>`

New password for the service credential (optional)

`--if-version-ctr-match <IF_VERSION_CTR_MATCH>`

Update only if the registration's version counter (the Version Counter
column of extension-service show) matches this value. When you omit both
--service-vpc-family and --clear-service-vpc, the CLI defaults this
value to the version counter it read.

`--observability <OBSERVABILITY>`

JSON array containing a defined set of extension observability configs
(optional)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service update --id 12345678-1234-5678-90ab-cdef01234567 --description "Updated telemetry agent" --data ''
nico-admin-cli extension-service update --id 12345678-1234-5678-90ab-cdef01234567 --data '{"repoURL":"oci://registry.example.com/charts","chartName":"my-service","chartVersion":"2.0.0","serviceID":"my-service","deployInCluster":false,"security":{"privileged":false}}'
nico-admin-cli extension-service update --id 12345678-1234-5678-90ab-cdef01234567 --service-vpc-family ipv4 --if-version-ctr-match 3 --data '{"repoURL":"oci://registry.example.com/charts","chartName":"my-service","chartVersion":"2.0.0","serviceID":"my-service","deployInCluster":false,"security":{"privileged":false}}'
nico-admin-cli extension-service update --id 12345678-1234-5678-90ab-cdef01234567 --clear-service-vpc --data '{"repoURL":"oci://registry.example.com/charts","chartName":"my-service","chartVersion":"2.0.0","serviceID":"my-service","deployInCluster":false,"security":{"privileged":false}}'
nico-admin-cli extension-service update --id 12345678-1234-5678-90ab-cdef01234567 --name my-renamed-service --description "Updated telemetry agent" --registry-url my-registry.example.com --username admin --password mynewpassword --data '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"my-service"},"spec":{"containers":[{"name":"service","image":"my-registry.example.com/my-service:2.0"}]}}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
