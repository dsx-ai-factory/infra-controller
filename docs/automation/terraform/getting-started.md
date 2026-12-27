# Getting Started with the NICo Terraform Provider

The `nico` Terraform provider manages NICo resources declaratively in HCL —
VPCs, allocations, instances, networking, and more — with `terraform plan` previews,
drift detection, and `terraform import` support.

Machines are an exception: NICo discovers them through its inventory, so the
`nico_machine` resource cannot create one. Bring an existing machine under
management with [`terraform import`](https://developer.hashicorp.com/terraform/cli/import).

Removing an imported machine resource from your configuration — or running
`terraform destroy` — sends a DELETE request for it. When the machine is still
present on the Site, the API rejects that request and destroy fails. To stop
managing a machine that still exists, remove both its state entry and its
`nico_machine` resource block — keeping the block would schedule a creation
on the next plan:

```bash
terraform state rm nico_machine.<name>
```

Then delete the `nico_machine.<name>` resource block from your configuration
before the next `terraform plan` or `terraform apply`.

## Installation

> **Note:** the provider is not published to the Terraform Registry yet; publication is
> tracked in [#7038](https://github.com/dsx-ai-factory/infra-controller/issues/7038).
> Until then, build it from an `infra-controller` checkout — the generated Go files are
> build artifacts, so generate them first:
>
> ```bash
> git clone https://github.com/dsx-ai-factory/infra-controller
> cd infra-controller && make terraform    # needs Go and PyYAML
> cd contrib/terraform && go build -o terraform-provider-nvidia-infra-controller
> ```
>
> Then point `dev_overrides` at the `contrib/terraform` directory in your CLI
> configuration (`~/.terraformrc`):
>
> ```hcl
> provider_installation {
>   dev_overrides {
>     "dsx-ai-factory/nvidia-infra-controller" = "/path/to/infra-controller/contrib/terraform"
>   }
>   direct {}
> }
> ```
>
> Your configuration must still declare the provider source so Terraform can match `nico`
> to the overridden binary:
>
> ```hcl
> terraform {
>   required_providers {
>     nico = {
>       source = "dsx-ai-factory/nvidia-infra-controller"
>     }
>   }
> }
> ```
>
> With `dev_overrides` active, Terraform uses the local binary and skips `terraform init`
> for this provider.

Once published, install it with:

```hcl
terraform {
  required_providers {
    nico = {
      source  = "dsx-ai-factory/nvidia-infra-controller"
      # The version tracks the NICo release the provider was generated from.
      version = "~> 2.9"
    }
  }
}
```

## Authentication

Configure the provider with your NICo API credentials:

```hcl
provider "nico" {
  endpoint = var.nico_endpoint    # or set NICO_ENDPOINT
  token    = var.nico_token       # or set NICO_TOKEN
  org      = var.nico_org         # or set NICO_ORG
}
```

Each attribute is optional and falls back to its environment variable. Declare the
token variable with `sensitive = true`, or pass it through `NICO_TOKEN` instead of
the attribute — note that the token still reaches Terraform state if a resource
echoes it. The [Ansible collection](../ansible/getting-started.md) uses
`NVIDIA_NICO_*` variable names for the same API; the provider's shorter `NICO_*`
names are scoped to the provider.

## Example configuration

```hcl
resource "nico_vpc" "main" {
  site_id = var.site_id
  name    = "production"
}

resource "nico_allocation" "gpu" {
  site_id   = var.site_id
  tenant_id = var.tenant_id
  name      = "gpu-pool"

  # The REST model requires exactly one allocation constraint. Nested
  # attributes take assignment syntax (a list of objects), not blocks.
  allocation_constraints = [{
    resource_type    = "InstanceType"
    resource_type_id = var.instance_type_id
    constraint_type  = "Reserved"
    constraint_value = 10
  }]
}

data "nico_machine" "worker" {
  id = var.machine_id
}
```

## Provider source layout

Like the [Ansible collection](../ansible/getting-started.md), the provider is a
generated artifact of this repository:

- The provider scaffolding (`main.go`, `client.go`, `provider.go`, `go.mod`) is
  committed under [`contrib/terraform/`](https://github.com/dsx-ai-factory/infra-controller/tree/main/contrib/terraform).
- The resource and data source Go files (`resource_*.go`, `data_source_*.go`,
  `resources_registry.go`) are regenerated from the NICo OpenAPI spec by
  `make terraform` and are never committed. Because nothing generated is
  stored, it cannot go stale: CI proves accuracy instead — a unit test
  asserts every spec entry the admission policy covers yields a generated
  file (and that no file exists without one), and the generated code is
  built, vetted, and gofmt-checked. A `terraform-ci.yml` job also posts the
  provider surface delta (base branch vs pull request head) to the run
  summary, so reviewers see which resources a spec change adds or removes.
- On each NICo release tag, [terraform-publish.yml](https://github.com/dsx-ai-factory/infra-controller/blob/main/.github/workflows/terraform-publish.yml)
  regenerates the provider and opens a pull request in
  [dsx-ai-factory/terraform-provider-nvidia-infra-controller](https://github.com/dsx-ai-factory/terraform-provider-nvidia-infra-controller),
  the repository the Terraform Registry requires for publication. A maintainer
  merges that pull request and cuts the provider release that publishes it.
  That repository and a `PROVIDER_REPO_TOKEN` secret (contents read/write and
  pull-request write on it) must exist before the first release sync runs —
  until then the workflow fails at the provider-repository checkout instead of
  opening the pull request.

Imperative operations (batch creates, validation, power, firmware, decommission
and factory-reset actions) are deliberately not modeled as Terraform resources —
they are [Ansible modules](../ansible/modules/index.md) instead. Endpoints whose
only operations are writes produce no Terraform surface at all, because a
declarative resource must be readable to refresh its state.

## Resource and data source reference

The resource and data source reference will be available on the provider's
[Terraform Registry page](https://registry.terraform.io/providers/dsx-ai-factory/nvidia-infra-controller)
once it is published ([#7038](https://github.com/dsx-ai-factory/infra-controller/issues/7038)).
The provider surface for the current spec is reproducible locally with
`make terraform`.
