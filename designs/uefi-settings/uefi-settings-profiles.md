# UEFI Settings Profiles

**Issues:** #1061, #3374
**Owner:** @ronaldzhanje
**Status:** Proposed

## 1. The problem

NICo writes UEFI settings through each server's BMC, and locks the BMC so nothing else can. Today the settings come from two places:

- Fixed settings in each vendor's driver.
- One list per vendor and model in the site config (`bios_profiles`), with one choice for the whole site (`selected_profile`).

That leaves these gaps:

- The settings live in a config file, not as data behind an API.
- Each model gets one value per setting, so different workloads can't get different settings.
- Release only checks the settings in that list. Anything else that changed stays for the next tenant.
- Drift is not fixed and raises no health alert.
- Servers that come back from repair with different settings go unnoticed.

## 2. Use cases

Each use case passes two tests: the right value differs by workload, and the OS or kernel parameters can't change it. Firmware sets up the hardware before Linux starts; kernel options tune how Linux uses it.

![UEFI settings or kernel options](uefi-settings-or-kernel-options.png)

- **Confidential compute.** SEV-SNP on AMD and TDX on Intel need firmware to turn on memory encryption.
- **Memory layout.** NPS on AMD and SNC on Intel split each CPU into memory zones at startup. Memory-bound and latency-sensitive workloads want more zones. Most GPU and VM workloads want one.
- **Grace EGM on GB200 and GB300.** It sets aside host memory for GPU virtual machines. Bare-metal tenants want it off to keep that memory.

Out of scope:

- **IOMMU, SR-IOV and CPU virtualization** stay on in the BIOS as each driver's fixed settings, since Linux only finds them when the BIOS turns them on. A tenant switches the IOMMU off or to passthrough in Linux (`intel_iommu=off`, `iommu=pt`). The Lenovo XCC driver sets CPU virtualization but leaves VT-d off today, which is a separate driver fix.
- **SMT, PCIe ACS and C-states** can be changed from the OS when the baseline allows it.
- **Secure Boot** is covered by #9607.

## 3. Proposal

Two objects, both stored in NICo's database:

- **Baseline:** one per hardware type (vendor and model). Set by provider admins. It replaces the site config list.
- **UEFI settings profile:** published by provider admins and picked by a tenant when creating an instance.

```mermaid
flowchart LR
  op[Provider admin] -->|1 sets| base[(Baseline per hardware type)]
  op -->|2 publishes| prof[(UEFI settings profiles)]
  tenant[Tenant] -->|3 creates an instance with a profile| nico[NICo]
  base --> nico
  prof --> nico
  nico -->|4 writes before first boot| bmc[Host BMC]
  nico -->|5 writes the baseline back at release| bmc
```

## 4. Baseline

- **Purpose:** the operator's standard settings per hardware type, such as performance mode and power and thermal limits, checked and fixed across vendors (#3374).
- **Hardware type:** the hardware class NICo derives from the BMC's manufacturer and model (`crates/api-model/src/site_explorer/mod.rs:81-97`), as attestation profiles use (#6402), without their `any` fallback.
- **Settings:** the vendor's own setting names and values.
- **Version:** with an optional `if_version_match`, as for attestation profiles, and `updated_by` set by NICo.
- **Rule:** it covers every setting any profile for that hardware type can change, including earlier versions held by instances from allocation until their release completes, so release can always put them back.
- **Names:** NICo checks them against the settings the BMC reports when it applies. Exploration doesn't record the BIOS attribute registry, so the API can't check names on save. NICo skips names the BMC doesn't report and lists them in the alert.
- **No identity:** a machine whose BMC reports no manufacturer or model falls into one shared hardware class, so NICo gives it no baseline and refuses a baseline for that class.

## 5. UEFI settings profile

- **Name:** for example `numa-4-zones`.
- **Hardware types** it supports.
- **Settings:** common names. Each vendor's driver maps a common name to one or more of its own settings, as data. The first names are confidential compute, the memory NUMA mode and EGM. A profile with a name a driver can't map is rejected for that hardware.
- **Version:** with an optional `if_version_match`, as for attestation profiles, and `updated_by` set by NICo.
- **Fixed settings are off limits.** Profiles can't change a driver's fixed settings or the BMC lock. NICo rejects them on save.

## 6. Lifecycle

- **Instance creation:** the tenant picks a profile, a new field on the instance config like `power_profile`. NICo keeps a copy of the baseline and that profile version's settings with the instance, as it does for NIC firmware settings on an allocation (#7854), so a later edit or delete doesn't change what the instance gets.
- **Before first boot:** NICo writes the profile during provisioning (unlock, write, relock). If the machine already matches, it skips the write. Placing instances on machines that already match avoids the extra reboot.
- **Release:** cleanup writes the current baseline back, not the copy kept with the instance.
- **Free machine:** a baseline change applies in BootConfiguring. Today nothing re-applies a changed setting to a free machine: only a boot-interface change starts BootConfiguring (`crates/machine-controller/src/handler.rs:7596-7601`). This design changes it: saving a baseline re-checks that hardware type's free machines through the path maintenance end uses (`crates/api-core/src/handlers/bmc_endpoint_explorer.rs:615-632`), in batches so they don't all restart at once.
- **Running instance:** never changed. Today the boot config check can write UEFI settings on a live instance during reprovision, firmware update or custom PXE (`crates/machine-controller/src/handler.rs:10253-10262`, `:15374`) and DPU reprovision (`:5116`). This design changes it: those paths keep writing the fixed settings, but never the baseline or a profile.

## 7. Drift

`check_host_boot_config` compares the settings with the baseline plus the instance's profile, on every path that already calls it. For a running instance it uses the copy kept with the instance, so a later baseline change isn't drift. On a mismatch NICo raises a `UefiSettingsNotApplied` health alert, shown but not enforced at first. The baseline stays out of the in-effect check that can fail a host in PollingBiosSetup (`crates/machine-controller/src/handler/bios_config.rs:384-413`), so baseline drift only raises the alert. NICo fixes drift on free machines only, never on a tenant's.

## 8. Safety rules

- **Fixed settings stay fixed.** Each driver capability that writes UEFI settings (BIOS, lockdown, console, boot order) lists the settings it owns, as exact names or name patterns, since some BIOSes add suffixes. NICo refuses baselines and profiles that touch them. If NICo can't tell which driver handles one of those capabilities on a hardware type, it refuses the save and says which capability is missing and how to add a driver rule for it.
- **Writes happen only during NICo's own reboots.** Nothing stays staged on a tenant's machine, and pending changes are cleared on abort.
- **Dependent settings** (one that needs another to take effect first) get a limited number of passes, then a clear failure.
- **The TPM clear** runs only before the tenant's first boot.
- **Power, fan and memory error-handling settings** live in the baseline only.
- **Measured boot:** settings can change the boot measurements NICo checks before Ready, so each profile needs approved measurements. Today nothing ties measurements to UEFI settings (`crates/machine-controller/src/handler.rs:1426-1431`); approving measurements per profile comes with phase 2.
- **Failure is explicit.** The instance fails, and release returns the machine to the baseline.

## 9. Who wins

- **Source of truth:** NICo's database.
- **Order:** the driver's fixed settings, which can't be overridden; then the baseline; then the instance's profile for the settings it names. Today a caller's profile overrides a driver's fixed settings (`crates/bmc-drivers/src/bios/support.rs:19-39`), so a site config list can change them. This design changes it: fixed settings always win.
- **When the BMC differs:** NICo raises an alert, and fixes it if the machine is free.

## 10. Back to defaults

- **Baseline:** the baseline is the default, and release restores it.
- **Factory defaults:** the existing admin command with a restart (`nico-admin-cli redfish reset-bios --reboot`), on a free machine only, since the restart would interrupt a tenant. The reset only takes effect after the restart. Today that's a direct Redfish call, and nothing re-applies settings afterwards (`crates/admin-cli/src/redfish/cmds.rs:498`). This design changes it: NICo then re-checks the machine and re-applies its fixed settings and the baseline, as it does for drift on a free machine.

## 11. API

- **Core gRPC and admin CLI:**
  - Create, read, list, update and delete for baselines and profiles.
  - Deleting a baseline is refused while any instance on that hardware type is allocated, until its release completes, so release always has one to restore. Update it instead.
  - The profile field on instance creation.
  - A machine status with the profile, its version and drift per setting.
- **REST:** the same operations. Provider admins manage baselines and profiles. Tenants list profiles and pick one when creating an instance.

Core ships first, and REST follows in the next PR.

## 12. Moving from the site config

The site config list keeps working. On the driver system the database baseline overlays it one setting at a time on each host, as host firmware config does (#3034). The two are keyed differently: site config by vendor and model as the BMC reports them, baselines by hardware class. A host whose hardware class isn't recorded yet gets no baseline until it's explored again. Profiles run on the driver system only.

## 13. Precedent

This follows NIC firmware profiles (#7168, #7528, #7854, with the rules in #6686) and attestation profiles (#6402):

- Provider admins publish.
- The choice is captured at allocation.
- Running tenants are never changed.
- Release returns to the baseline.
- Conflicts fail explicitly.

## 14. Phases

1. Baselines in the database, plus the drift alert.
2. Profiles picked at instance creation.
3. If needed later: tenant-written profiles, and changes on a tenant's own reboot.

## 15. Open PRs this replaces

Once this design is approved:

- **#8327** (named profiles in the site config) closes, replaced by sections 4 and 5.
- **#8961** (drift) folds into phase 1.
- **#9704** (per-machine settings through the API) is reworked into the phase 1 core PR.
- **#9255** (re-apply at maintenance end) closes.
