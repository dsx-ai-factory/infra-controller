/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::fmt::Write;

use carbide_uuid::rack::RackGroupId;
use clap::Parser;
use color_eyre::eyre::WrapErr;
use model::nvlink_domain::NvLinkDomainMemberType;
use prettytable::{Table, row};
use rpc::admin_cli::OutputFormat;
use rpc::forge;
use uuid::Uuid;

use crate::cfg::dispatch::Dispatch;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;
use crate::{async_write, async_write_table_as_csv};

#[derive(Parser, Debug, Dispatch)]
// These inherited global flags are accepted for compatibility but do not affect this command.
#[command(defer = |cmd| cmd.mut_args(|arg| match arg.get_id().as_str() {
    "extended" | "sort_by" => arg.hide(true),
    _ => arg,
}))]
pub(crate) enum Cmd {
    /// Create immutable domain membership without configuring hardware
    #[command(
        long_about = "Create immutable domain membership without configuring hardware.\n\n\
        While a declaration exists, the racks field of its rack group cannot be changed and the group \
        cannot be deleted. Site-wide expected-rack-group replace-all and erase are also blocked. \
        These restrictions apply until the declarations have been removed."
    )]
    Create(Create),
    /// Show one declaration or list declarations in UUID order
    Show(Show),
    /// Request deletion of a domain; its positions remain reserved until cleanup
    ///
    /// Legacy declarations without controller state are removed immediately. In Created or
    /// Discovering, the controller removes the domain and releases its positions on reconciliation.
    /// Use nico-admin-cli nvlink-domain show <ID> to check for removal. The error
    /// nvlink_domain not found: <ID> means the declaration has been removed.
    Delete(Delete),
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Declare a named domain with a compute tray and an NVSwitch tray in an existing rack group:
    $ nico-admin-cli nvlink-domain create group-01 --name mini-a \
    --member 0:0:Compute --member 0:0:Switch

")]
pub(crate) struct Create {
    /// Existing external rack group ID; nonblank, at most 128 characters
    rack_group_id: RackGroupId,
    /// Tray position as RACK_INDEX:SLOT_INDEX:TYPE; repeat for each member.
    /// Rack index is zero-based. TYPE is Compute or Switch (case-sensitive).
    /// Positions must not already be claimed by a domain.
    /// RackGroup member matching and physical topology are not validated.
    #[arg(long = "member", required = true, value_parser = parse_member)]
    members: Vec<forge::NvLinkDomainMember>,
    /// Optional nonblank name, at most 256 characters; need not be unique
    #[arg(long)]
    name: Option<String>,
}

impl Run for Create {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let domain = ctx
            .api_client
            .0
            .create_nv_link_domain(forge::CreateNvLinkDomainRequest {
                rack_group_id: Some(self.rack_group_id),
                name: self.name,
                members: self.members,
            })
            .await
            .wrap_err("creating NVLink domain")?;
        render(
            ctx,
            forge::NvLinkDomainList {
                domains: vec![domain],
            },
        )
        .await
    }
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

List all declarations:
    $ nico-admin-cli nvlink-domain show

List declarations in one rack group:
    $ nico-admin-cli nvlink-domain show --rack-group-id group-01

Show one declaration:
    $ nico-admin-cli nvlink-domain show 12345678-1234-5678-90ab-cdef01234567

")]
pub(crate) struct Show {
    /// Declaration UUID, not an observed NMX-C domain UUID; omission lists all
    id: Option<Uuid>,
    /// Filter by external rack group ID; cannot be combined with a declaration ID
    #[arg(long, conflicts_with = "id")]
    rack_group_id: Option<RackGroupId>,
}

impl Run for Show {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let mut result = forge::NvLinkDomainList::default();
        if let Some(id) = self.id {
            result.domains.push(
                ctx.api_client
                    .0
                    .get_nv_link_domain(forge::NvLinkDomainRequest {
                        id: Some(id.into()),
                    })
                    .await
                    .wrap_err("getting NVLink domain")?,
            );
        } else {
            let ids = ctx
                .api_client
                .0
                .find_nv_link_domain_ids(forge::NvLinkDomainSearchFilter {
                    rack_group_id: self.rack_group_id,
                })
                .await
                .wrap_err("listing NVLink domain IDs")?;
            let page_size = ctx
                .api_client
                .effective_chunk_size(ctx.config.page_size.max(1))
                .await?;
            for ids in ids.ids.chunks(page_size) {
                let page = ctx
                    .api_client
                    .0
                    .find_nv_link_domains_by_ids(forge::NvLinkDomainsByIdsRequest {
                        ids: ids.to_vec(),
                    })
                    .await
                    .wrap_err("loading NVLink domains")?;
                result.domains.extend(page.domains);
            }
        }
        render(ctx, result).await
    }
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Request deletion of a domain:
    $ nico-admin-cli nvlink-domain delete 12345678-1234-5678-90ab-cdef01234567

")]
pub(crate) struct Delete {
    /// Declaration UUID. A missing declaration returns an error. Deleting
    /// does not change hardware or observed NVLink domains.
    #[arg(verbatim_doc_comment)]
    id: Uuid,
}

impl Run for Delete {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        ctx.api_client
            .0
            .delete_nv_link_domain(forge::NvLinkDomainRequest {
                id: Some(self.id.into()),
            })
            .await
            .wrap_err("deleting NVLink domain")?;
        Ok(())
    }
}

async fn render(
    ctx: &mut RuntimeContext,
    domains: forge::NvLinkDomainList,
) -> CarbideCliResult<()> {
    match ctx.config.format {
        OutputFormat::Json => {
            let value =
                serde_json::to_string_pretty(&domains).wrap_err("serializing NVLink domains")?;
            async_write!(ctx.output_file, "{value}\n").wrap_err("writing NVLink domains")?;
        }
        OutputFormat::Yaml => {
            let value = serde_yaml::to_string(&domains).wrap_err("serializing NVLink domains")?;
            async_write!(ctx.output_file, "{value}").wrap_err("writing NVLink domains")?;
        }
        OutputFormat::AsciiTable | OutputFormat::Csv => {
            let mut table = Table::new();
            table.set_titles(row![
                "Domain ID",
                "Rack Group ID",
                "Name",
                "Member Positions",
                "State",
                "Deletion Requested At"
            ]);
            for domain in domains.domains {
                let mut member_positions = String::new();
                for (index, member) in domain.members.iter().enumerate() {
                    if index != 0 {
                        member_positions.push_str(", ");
                    }
                    if let Some(rack_index) = member.rack_index {
                        write!(member_positions, "{rack_index}")?;
                    }
                    member_positions.push(':');
                    if let Some(slot_index) = member.slot_index {
                        write!(member_positions, "{slot_index}")?;
                    }
                    write!(member_positions, ":{}", member.component_type)?;
                }
                let state = domain
                    .status
                    .and_then(|status| status.lifecycle)
                    .map(|lifecycle| {
                        serde_json::from_str::<model::nvlink_domain::NvLinkDomainState>(
                            &lifecycle.state,
                        )
                        .map(|state| state.to_string())
                        .unwrap_or(lifecycle.state)
                    })
                    .unwrap_or_default();
                table.add_row(row![
                    domain.id.map(|id| id.value).unwrap_or_default(),
                    domain
                        .rack_group_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    domain.name.unwrap_or_default(),
                    member_positions,
                    state,
                    domain
                        .deleted
                        .map(|time| time.to_string())
                        .unwrap_or_default(),
                ]);
            }
            if ctx.config.format == OutputFormat::Csv {
                async_write_table_as_csv!(ctx.output_file, table)
                    .wrap_err("writing NVLink domain CSV")?;
            } else {
                async_write!(ctx.output_file, "{table}").wrap_err("writing NVLink domain table")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

fn parse_member(value: &str) -> Result<forge::NvLinkDomainMember, String> {
    let parts: Vec<_> = value.split(':').collect();
    let [rack, slot, kind] = parts.as_slice() else {
        return Err("expected RACK_INDEX:SLOT_INDEX:TYPE".into());
    };
    let component_type: NvLinkDomainMemberType =
        kind.parse().map_err(|_| "type must be Compute or Switch")?;
    Ok(forge::NvLinkDomainMember {
        rack_index: Some(rack.parse().map_err(|_| "rack index must be a uint32")?),
        slot_index: Some(slot.parse().map_err(|_| "slot index must be a uint32")?),
        component_type: component_type.to_string(),
    })
}
