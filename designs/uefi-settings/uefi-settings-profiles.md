# UEFI Settings Profiles

**Issues:** #1061, #3374
**Owner:** @ronaldzhanje
**Status:** Proposed

## 1. The problem

NICo writes UEFI settings through each server's BMC, and locks the BMC so nothing else can. Today the settings come from two places:

- Fixed settings in each vendor's driver.
- One list per vendor and model in the site config (`bios_profiles`), with one choice for the whole site (`selected_profile`).

That leaves these gaps:

- Tenants can't pick settings per instance, because the only BIOS list is one site-wide config per vendor and model, so different workloads can't get different settings.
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

Two objects:

- **Baseline:** the site config's BIOS list for each vendor and model. Set by provider admins.
- **UEFI settings profile:** stored in NICo's database, published by provider admins and picked by a tenant when creating an instance.

```mermaid
flowchart LR
  op[Provider admin] -->|1 sets in the site config| base[(Baseline per vendor and model)]
  op -->|2 publishes| prof[(UEFI settings profiles)]
  tenant[Tenant] -->|3 creates an instance with a profile| nico[NICo]
  base --> nico
  prof --> nico
  nico -->|4 writes before first boot| bmc[Host BMC]
  nico -->|5 writes the baseline back at release| bmc
```

## 4. Baseline

- **Purpose:** the operator's standard settings per hardware type, such as performance mode and power and thermal limits, checked and fixed across vendors (#3374).
- **Where:** the site config's BIOS list (`bios_profiles` with `selected_profile`), keyed by vendor and model. Main already feeds this list to both backends (`crates/machine-controller/src/platform_config/legacy.rs:84-107` for libredfish, `crates/machine-controller/src/platform_config.rs:56-69` for the drivers).
- **Settings:** the vendor's own setting names and values.
- **Coverage check:** when NICo applies a profile, every setting the profile changes must be in that host's baseline, so release can put it back. If one is missing, NICo skips it and raises the not-applied alert.
- **Names:** NICo checks them against the settings the BMC reports when it applies. NICo skips names the BMC doesn't report and lists them in the alert.

## 5. UEFI settings profile

- **Name:** for example `numa-4-zones`.
- **Hardware** it supports, named by vendor and model the way the site config's BIOS list is, so a profile and a baseline match the same hosts.
- **Settings:** common names, the vendor's own setting names, or both.
  - **Common names:** each vendor's driver maps a common name to one or more of its own settings, as data. The first names are confidential compute, the memory NUMA mode and EGM. A profile with a name a driver can't map is rejected for that hardware.
  - **Vendor settings:** the vendor's own names and values, as in the baseline, so a provider can use a new setting without a NICo code change. The coverage and name checks in section 4 apply. NICo rejects a profile that sets the same setting through a common name and directly.
- **Version:** with an optional `if_version_match`, as for attestation profiles, and `updated_by` set by NICo.
- **Fixed settings are off limits.** Profiles can't change a driver's fixed settings or the BMC lock. NICo rejects them on save.
- **Driver system only:** profiles need `bmc_backend = "drivers"`.

## 6. Lifecycle

- **Instance creation:** the tenant picks a profile, a new field on the instance config like `power_profile`. NICo keeps a copy of the baseline and that profile version's settings with the instance, as it does for NIC firmware settings on an allocation (#7854), so a later edit or delete doesn't change what the instance gets.
- **Before first boot:** NICo writes the profile during provisioning (unlock, write, relock). If the machine already matches, it skips the write. Placing instances on machines that already match avoids the extra reboot.
- **Release:** cleanup writes the current baseline back, not the copy kept with the instance. The copy is what section 7 checks a running instance against.
- **Free machine:** a baseline change applies in BootConfiguring. Today nothing re-applies a changed setting to a free machine: only a boot-interface change starts BootConfiguring (`crates/machine-controller/src/handler.rs:7596-7601`). This design changes it: a change to the site config's BIOS list re-checks that vendor and model's free machines through the path maintenance end uses (`crates/api-core/src/handlers/bmc_endpoint_explorer.rs:615-632`), in batches so they don't all restart at once.
- **Running instance:** never changed. Today the boot config check can write UEFI settings on a live instance during reprovision, firmware update or custom PXE (`crates/machine-controller/src/handler.rs:10253-10262`, `:15374`) and DPU reprovision (`:5116`). This design changes it: those paths keep writing the fixed settings, but never the baseline or a profile.

## 7. Drift

`check_host_boot_config` compares the settings with the baseline plus the instance's profile, on every path that already calls it. For a running instance it uses the copy kept with the instance, so a later baseline change isn't drift. On a mismatch NICo raises a `UefiSettingsNotApplied` health alert, shown but not enforced at first. The baseline stays out of the in-effect check that can fail a host in PollingBiosSetup (`crates/machine-controller/src/handler/bios_config.rs:384-413`), so baseline drift only raises the alert. NICo fixes drift on free machines only, never on a tenant's.

## 8. Safety rules

- **Fixed settings stay fixed.** Each driver capability that writes UEFI settings (BIOS, lockdown, console, boot order) lists the settings it owns, as exact names or name patterns, since some BIOSes add suffixes. NICo refuses profiles that touch them, and fixed settings win over a baseline entry that does. If NICo can't tell which driver handles one of those capabilities on a hardware type, it refuses the save and says which capability is missing and how to add a driver rule for it.
- **Writes happen only during NICo's own reboots.** Nothing stays staged on a tenant's machine, and pending changes are cleared on abort.
- **Dependent settings** (one that needs another to take effect first) get a limited number of passes, then a clear failure.
- **The TPM clear** runs only in release scrubbing. The profile write before handover skips it.
- **Power, fan and memory error-handling settings** belong in the baseline. They get no common names, and providers keep them out of a profile's vendor settings.
- **Measured boot:** settings can change the boot measurements NICo checks before Ready, so each profile needs approved measurements. Today nothing ties measurements to UEFI settings (`crates/machine-controller/src/handler.rs:1426-1431`); approving measurements per profile comes with phase 2.
- **Failure is explicit.** The instance fails, and release returns the machine to the baseline.

## 9. Who wins

- **Source of truth:** the site config for the baseline, NICo's database for profiles.
- **Order:** the driver's fixed settings, which can't be overridden; then the baseline; then the instance's profile for the settings it names. Today a caller's profile overrides a driver's fixed settings (`crates/bmc-drivers/src/bios/support.rs:19-39`), so a site config list can change them. This design changes it: fixed settings always win.
- **When the BMC differs:** NICo raises an alert, and fixes it if the machine is free.

## 10. Back to defaults

- **Baseline:** the baseline is the default, and release restores it.
- **Factory defaults:** the existing admin command with a restart (`nico-admin-cli redfish reset-bios --reboot`), on a free machine only, since the restart would interrupt a tenant. The reset only takes effect after the restart. Today that's a direct Redfish call, and nothing re-applies settings afterwards (`crates/admin-cli/src/redfish/cmds.rs:498`). This design changes it: NICo then re-checks the machine and re-applies its fixed settings and the baseline, as it does for drift on a free machine.

## 11. API

- **Core gRPC and admin CLI:**
  - Create, read, list, update and delete for profiles.
  - The profile field on instance creation.
  - A machine status with the profile, its version and drift per setting.
- **REST:** the same operations. Provider admins manage profiles. Tenants list profiles and pick one when creating an instance.

Core ships first, and REST follows in the next PR.

## 12. Later

A database baseline and API can come later, if operators need to change the baseline by API or from one place for many sites.

## 13. Precedent

This follows NIC firmware profiles (#7168, #7528, #7854, with the rules in #6686) and attestation profiles (#6402):

- Provider admins publish.
- The choice is captured at allocation.
- Running tenants are never changed.
- Release returns to the baseline.
- Conflicts fail explicitly.

## 14. Phases

1. The drivers' fixed settings (#9798), and applying the site config baseline with the not-applied alert.
2. Profiles picked at instance creation.
3. If needed later: tenant-written profiles, and changes on a tenant's own reboot.

## 15. Open PRs this replaces

Once this design is approved:

- **#8327** (named profiles in the site config) closes, replaced by sections 4 and 5.
- **#8961** (drift) folds into phase 1.
- **#9704** (per-machine settings through the API) is replaced by profiles in phase 2.
- **#9255** (re-apply at maintenance end) closes.
