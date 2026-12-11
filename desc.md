In topology-free BF3 and generic BF4 deployments, the static inventory claims VF0–VF13, but the hardware provisions 16 host VFs by default and instance admission accepts any VF in that mode. An instance placed on VF14 or VF15 reaches Ready with no HBN port and no DHCP endpoint, so it has no network and nothing reports it. The topology-free DHCP ACL already drops host DHCP on `pf0vf0_if`–`pf0vf15_if`, so nothing else can answer on those VFs either. Hypervisors usually pick the VF for an SR-IOV VM, so whether a VM gets a network depends on a number no one chose.

The VF0–VF13 layout is kept on purpose (#4570): changing it changes ServiceInterfaces and the DPUFlavor, so existing DPUs would need re-ingestion. Like `dhcp_on_all_static_vfs` (#9700), this change keeps that guarantee by being opt-in:

- carbide-dpf: `with_static_vfs_through_vf15()` inserts `pf0vf14` and `pf0vf15` after their predecessor, each chaining HBN (`pf0vfN_if`) and DHCP (`d_pf0vfN_if`), the names intercept bridging uses. It skips VFs at or above `num_of_vfs`, stops at VF15, is idempotent, and leaves inventories without the static layout unchanged.
- api-core: new `dpf.static_vfs_through_vf15` (default false), applied in `build_dpf_interfaces_and_services` next to `dhcp_on_all_static_vfs` for topology-free BF3, BF3 GB200 and generic BF4. Startup rejects it unless `dhcp_on_all_static_vfs` is also true. Ignored with intercept bridging and for BF4 Astra.
- Docs: new row in `cfg/README.md` and one sentence in the static-inventory section.

## Related issues
Depends on #9700. Related: #8361.

## Testing
- [x] Unit tests added/updated
- [ ] Integration tests added/updated
- [ ] Manual testing performed
- [ ] No testing required (docs, internal refactor, etc.)

## Additional Notes
With the flag off nothing changes: same ServiceInterfaces, same flavor. With it on, VF14 and VF15 add two HBN interfaces, two DHCP endpoints and four SFs: NICo counts 37 endpoints for BF3 and 38 for generic BF4, and startup rejects a smaller `pf_total_sf_reserved`. Use 48, because DPF and DPU services use SFs NICo does not count. Each claimed VF also lowers the service-VPC slots that fit HBN's 32-interface limit by one. Enabling it on a site with ingested DPUs needs a one-time re-ingest. Lab validation on BF3 will follow as a comment.
