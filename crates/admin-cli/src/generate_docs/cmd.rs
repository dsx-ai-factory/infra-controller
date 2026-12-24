/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Generates the `docs/manuals/nico-admin-cli` markdown reference from the live clap command tree.
//!
//! The per-command pages are derived from the same man pages the
//! `generate-man` subcommand produces: we render every command's roff man page
//! with `clap_mangen`, convert each to GitHub-flavored markdown with `pandoc`,
//! and reorganize them into one directory per top-level command. Using the man
//! pages (rather than hand-walking clap's `about`/`after_long_help`) is what
//! gives each page its full SYNOPSIS and per-flag OPTIONS detail.
//!
//! Layout: `commands/<command>/<command>.md` is the base page for a top-level
//! command, and each (flattened) descendant gets `commands/<command>/<command>-<sub>.md`
//! beside it, cross-linked via a breadcrumb and a Subcommands table. The four
//! domain index pages (Hardware/Network/Tenant/Admin) are written from
//! [`crate::cfg::cli_options::domain_for_command`]. The hand-authored
//! `README.md` overview is not touched.

use std::fmt::Write as _;
use std::path::Path;

use clap::{Command, CommandFactory};
use eyre::Context;

use crate::cfg::cli_options::{CliDomain, CliOptions, domain_for_command};
use crate::errors::{CarbideCliError, CarbideCliResult};

const BIN: &str = "nico-admin-cli";
const DOMAINS: [CliDomain; 4] = [
    CliDomain::Hardware,
    CliDomain::Network,
    CliDomain::Tenant,
    CliDomain::Admin,
];

fn command_tree() -> Command {
    let mut root = CliOptions::command()
        .name(BIN)
        .disable_help_subcommand(true);
    // Clap fills in full command paths and inherited global options during
    // build; synopsis rendering needs the same tree as clap_mangen.
    root.build();
    root
}

pub(super) fn generate(out_dir: &Path) -> CarbideCliResult<()> {
    let root = command_tree();

    // Render every command's roff man page into a scratch directory. clap_mangen
    // names each file by the full command path joined with '-' (e.g.
    // `nico-admin-cli-vpc-show.1`), which we reconstruct per node below.
    let man_dir = std::env::temp_dir().join("nico-admin-cli-cli-docs-man");
    std::fs::remove_dir_all(&man_dir).ok();
    std::fs::create_dir_all(&man_dir)?;
    clap_mangen::generate_to(root.clone(), &man_dir)?;

    // One directory per top-level command, holding that command's page plus a
    // page for each (flattened) descendant. Rebuilt from scratch so a renamed or
    // removed command can't leave a stale page behind.
    let commands_dir = out_dir.join("commands");
    std::fs::remove_dir_all(&commands_dir).ok();
    std::fs::create_dir_all(&commands_dir)?;

    // (name, one-line description, domain) for every visible top-level command,
    // used to build the domain index pages.
    let mut top_level: Vec<(String, String, CliDomain)> = Vec::new();

    for sub in root.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let name = sub.get_name().to_string();
        let about = first_line(&styled(sub.get_about()));
        let domain = domain_for_command(&name).ok_or_else(|| {
            CarbideCliError::GenericError(format!(
                "command `{name}` has no CLI-docs domain; add it to \
                 crates/admin-cli/cli_domains.yaml"
            ))
        })?;

        let dir = commands_dir.join(&name);
        std::fs::create_dir_all(&dir)?;
        render_node(
            sub,
            vec![BIN.to_string(), name.clone()],
            domain,
            &man_dir,
            &dir,
        )?;

        top_level.push((name, about, domain));
    }

    top_level.sort_by(|a, b| a.0.cmp(&b.0));

    for domain in DOMAINS {
        let rows: Vec<&(String, String, CliDomain)> =
            top_level.iter().filter(|c| c.2 == domain).collect();
        std::fs::write(
            out_dir.join(format!("{}.md", slug(domain))),
            render_domain_index(domain, &rows),
        )?;
    }

    std::fs::remove_dir_all(&man_dir).ok();
    Ok(())
}

/// Writes the markdown page for `cmd` (whose full path from the binary is
/// `path`, e.g. `["nico-admin-cli", "vpc", "show"]`) and recurses into its
/// visible subcommands. Every page for one top-level command lives flat in
/// `dir`, named by the path below the binary joined with '-' (so `vpc show`
/// becomes `vpc-show.md`).
fn render_node(
    cmd: &Command,
    path: Vec<String>,
    domain: CliDomain,
    man_dir: &Path,
    dir: &Path,
) -> CarbideCliResult<()> {
    // The man page body, minus the sections we re-render ourselves: SUBCOMMANDS
    // (we emit a linked table) and EXTRA (the after_long_help examples, which
    // roff mangles — we re-render them from the clap command instead).
    let man_file = man_dir.join(format!("{}.1", path.join("-")));
    let body = strip_sections(&man_to_markdown(&man_file)?, &["SUBCOMMANDS", "EXTRA"]);
    let body = clean_pandoc_markdown(&format_markdown_links(&body));
    let body = if uses_clap_synopsis(&path) {
        let usage = cmd.clone().render_usage().to_string();
        replace_synopsis(&body, usage.strip_prefix("Usage: ").unwrap_or(&usage))
    } else {
        body
    };

    let children: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .collect();

    std::fs::write(
        dir.join(format!("{}.md", stem(&path))),
        render_command_page(cmd, &path, domain, &body, &children),
    )?;

    for child in &children {
        let mut child_path = path.clone();
        child_path.push(child.get_name().to_string());
        render_node(child, child_path, domain, man_dir, dir)?;
    }
    Ok(())
}

fn render_command_page(
    cmd: &Command,
    path: &[String],
    domain: CliDomain,
    body: &str,
    children: &[&Command],
) -> String {
    let mut s = String::new();
    writeln!(s, "# `{}`\n", path.join(" ")).ok();
    writeln!(s, "{}\n", breadcrumb(path, domain)).ok();

    // SYNOPSIS / DESCRIPTION / OPTIONS lifted from the man page.
    writeln!(s, "{}\n", body.trim_end()).ok();

    if let Some(examples) = render_examples(cmd, path) {
        writeln!(s, "## Examples\n\n{examples}\n").ok();
    }

    if !children.is_empty() {
        s.push_str("## Subcommands\n\n| Subcommand | Description |\n|---|---|\n");
        // Children live beside this page; their stem extends this command's.
        let prefix = stem(path);
        for child in children {
            let child_name = child.get_name();
            writeln!(
                s,
                "| [`{child_name}`](./{prefix}-{child_name}.md) | {} |",
                first_line(&styled(child.get_about()))
            )
            .ok();
        }
        s.push('\n');
    }

    s.push_str("---\n\n");
    writeln!(
        s,
        "**Related:** [{} commands](../../{}.md) · [CLI reference index](../../README.md)",
        domain.title(),
        slug(domain),
    )
    .ok();
    s
}

fn render_domain_index(domain: CliDomain, rows: &[&(String, String, CliDomain)]) -> String {
    let mut s = String::new();
    writeln!(s, "# CLI reference — {}\n", domain.title()).ok();
    writeln!(s, "{}\n", intro(domain)).ok();
    s.push_str(
        "For build and connection setup, refer to the [NICo Admin CLI guide](../nico-admin-cli.md). \
         Browse all command groups in the [CLI reference index](./README.md).\n\n\
         | Command | Description |\n|---|---|\n",
    );
    for (name, about, _) in rows {
        let about = if about.is_empty() {
            String::new()
        } else if about.ends_with('.') {
            about.clone()
        } else {
            format!("{about}.")
        };
        writeln!(s, "| [`{name}`](./commands/{name}/{name}.md) | {about} |").ok();
    }
    s
}

// ---- helpers ----

/// The page stem for a command path: the path below the binary joined with '-'
/// (`["nico-admin-cli", "vpc", "show"]` -> `"vpc-show"`). Both the file name
/// and the in-directory links use this.
fn stem(path: &[String]) -> String {
    path[1..].join("-")
}

/// A one-line navigation trail: the domain index, then each ancestor command as
/// a link, then the current command in bold.
fn breadcrumb(path: &[String], domain: CliDomain) -> String {
    let mut parts = vec![format!(
        "[{} commands](../../{}.md)",
        domain.title(),
        slug(domain)
    )];
    // Ancestors are everything between the binary and this command; each links
    // to its own page (which shares this directory).
    for depth in 2..path.len() {
        let ancestor = &path[depth - 1];
        let ancestor_stem = path[1..depth].join("-");
        parts.push(format!("[{ancestor}](./{ancestor_stem}.md)"));
    }
    parts.push(format!(
        "**{}**",
        path.last()
            .expect("a command path always has at least the binary")
    ));
    format!("*{}*", parts.join(" › "))
}

/// Removes the named top-level (`## `) sections from pandoc's markdown, heading
/// included, up to the next `## ` heading or end of document. Matching is
/// case-insensitive on the section title (man sections are single words like
/// `SUBCOMMANDS`).
fn strip_sections(md: &str, names: &[&str]) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in md.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            skipping = names.iter().any(|n| heading.trim().eq_ignore_ascii_case(n));
            if skipping {
                continue;
            }
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Turns documentation references used in terminal help into links that render
/// correctly in generated command-reference pages. Terminal help keeps the
/// plain reference, while the Markdown reference gains a reader-friendly label.
fn format_markdown_links(md: &str) -> String {
    md.replace(
        "docs/configuration/templated-ipxe-operating-systems.md",
        "[Templated iPXE Operating Systems](../../../../configuration/templated-ipxe-operating-systems.md)",
    )
    .replace(
        "https://docs.rs/duration-str/latest/duration_str/",
        "[duration-str documentation](https://docs.rs/duration-str/latest/duration_str/)",
    )
    .replace(
        "https://grafana.example.com",
        "[https://grafana.example.com](https://grafana.example.com)",
    )
    .replace(
        "https://github.com/NVIDIA/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/managed-host/managed-host-set-primary-interface.md",
        "[primary-interface command documentation](https://github.com/NVIDIA/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/managed-host/managed-host-set-primary-interface.md)",
    )
    .replace(
        "https://github.com/NVIDIA/infra-controller/blob/main/docs/configuration/tenant_management.md#phone-home",
        "[Phone-home](../../../../configuration/tenant_management.md#phone-home)",
    )
    .replace(
        "https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/configuration/credential-sources.md#ufm-ownership-policy",
        "[UFM Ownership Policy](../../../../configuration/credential-sources.md#ufm-ownership-policy)",
    )
    .replace(
        "https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/operations/firmware-updates/rack-component-firmware.md#sot-firmware-object-json",
        "[SOT firmware-object JSON](../../../../operations/firmware-updates/rack-component-firmware.md#sot-firmware-object-json)",
    )
    .replace(
        "https://github.com/dsx-ai-factory/infra-controller/pull/3706",
        "[PR #3706](https://github.com/dsx-ai-factory/infra-controller/pull/3706)",
    )
    .replace(
        "https://github.com/dsx-ai-factory/infra-controller/pull/6359",
        "[Core PATCH RPCs](https://github.com/dsx-ai-factory/infra-controller/pull/6359)",
    )
    .replace(
        "https://github.com/dsx-ai-factory/infra-controller/issues/6686",
        "[issue #6686](https://github.com/dsx-ai-factory/infra-controller/issues/6686)",
    )
    .replace(
        "https://host:50051",
        "[https://host:50051](https://host:50051)",
    )
}

/// Cleans up Pandoc's literal-oriented GFM rendering of a man page.
///
/// Pandoc escapes the brackets, angle brackets, pipes, and backticks used by
/// clap's command syntax. Those escapes render correctly, but make every page
/// unnecessarily difficult to read in source form. Render the synopsis and
/// option signatures as code, where the punctuation is naturally literal,
/// and remove the remaining safe escapes from prose.
fn clean_pandoc_markdown(md: &str) -> String {
    let mut out = String::new();
    let mut section = "";
    let mut synopsis_open = false;
    let mut in_inline_code = false;

    for line in md.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            if synopsis_open {
                out.push_str("```\n\n");
                synopsis_open = false;
            }

            section = heading.trim();
            out.push_str(line);
            out.push_str("\n\n");
            if section.eq_ignore_ascii_case("SYNOPSIS") {
                out.push_str("```text\n");
                synopsis_open = true;
            }
            continue;
        }

        if synopsis_open {
            if !line.is_empty() {
                out.push_str(&plain_cli_syntax(line));
                out.push('\n');
            }
            continue;
        }

        if section.eq_ignore_ascii_case("OPTIONS") && line.starts_with("**") && line.ends_with("  ")
        {
            let signature = plain_cli_syntax(line.trim_end());
            writeln!(out, "`{signature}`\n").ok();
            continue;
        }

        let had_hard_break = line.ends_with("  ");
        let line = line.trim_end_matches(' ');
        let line = line.strip_suffix('\\').unwrap_or(line);
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&clean_pandoc_prose(line, &mut in_inline_code));
            out.push('\n');
            if had_hard_break {
                out.push('\n');
            }
        }
    }

    if synopsis_open {
        out.push_str("```\n");
    }

    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

fn plain_cli_syntax(line: &str) -> String {
    line.replace("**", "")
        .replace('*', "")
        .replace("\\[", "[")
        .replace("\\]", "]")
        .replace("\\<", "<")
        .replace("\\>", ">")
        .replace("\\|", "|")
        .replace("\\`", "`")
}

/// Use Clap's usage where the man-page renderer loses argument values,
/// selector groups, or an explicit usage.
fn uses_clap_synopsis(path: &[String]) -> bool {
    matches!(
        (
            path.get(1).map(String::as_str),
            path.get(2).map(String::as_str),
        ),
        (Some("machine-validation"), Some("logs"))
            | (Some("redfish"), Some("simple-update"))
            | (Some("resource-pool"), Some("grow"))
            | (Some("machine"), Some("states"))
            | (
                Some("machine" | "instance" | "managed-host" | "switch"),
                Some("show")
            )
            | (Some("network-segment"), Some("add-prefix"))
            | (
                Some("instance"),
                Some("allocate" | "update-extension-services")
            )
            | (Some("nvlink-domain"), Some("create" | "show"))
            | (Some("logical-partition"), Some("set-multicast-limit"))
            | (Some("nvl-partition"), Some("recreate"))
            | (Some("firmware"), Some("nic" | "baseline"))
            | (Some("spx-maintenance"), _)
            | (
                Some("component-manager"),
                Some("component-reset" | "get-reset-status")
            )
    )
}

fn replace_synopsis(markdown: &str, usage: &str) -> String {
    const SYNOPSIS: &str = "## SYNOPSIS\n\n";
    let Some(start) = markdown.find(SYNOPSIS) else {
        return markdown.to_owned();
    };
    let content_start = start + SYNOPSIS.len();
    let Some(next_section) = markdown[content_start..].find("\n## ") else {
        return markdown.to_owned();
    };
    let content_end = content_start + next_section;
    format!(
        "{}{}{}{}\n```\n{}",
        &markdown[..start],
        SYNOPSIS,
        "```text\n",
        usage,
        &markdown[content_end..]
    )
}

/// Removes Pandoc escapes that are unnecessary in normal prose. Escaped angle
/// brackets are converted to code spans so placeholders cannot be interpreted
/// as HTML. Angle brackets already inside an escaped backtick pair stay in the
/// surrounding code span.
fn clean_pandoc_prose(line: &str, in_inline_code: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = line;

    while let Some(pos) = rest.find('\\') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];

        if let Some(after) = rest.strip_prefix("\\`") {
            out.push('`');
            *in_inline_code = !*in_inline_code;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\<") {
            if let Some(end) = after.find("\\>") {
                let value = after[..end].trim_matches('*').replace("\\|", "|");
                if *in_inline_code {
                    write!(out, "<{value}>").ok();
                } else {
                    write!(out, "`<{value}>`").ok();
                }
                rest = &after[end + 2..];
            } else if *in_inline_code {
                out.push('<');
                rest = after;
            } else {
                out.push_str("\\<");
                rest = after;
            }
        } else if let Some(after) = rest.strip_prefix("\\>") {
            out.push('>');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\[") {
            out.push('[');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\]") {
            out.push(']');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\|") {
            out.push('|');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\#") {
            out.push_str("`#`");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\*") {
            out.push_str("`*`");
            rest = after;
        } else {
            out.push('\\');
            rest = &rest[1..];
        }
    }

    out.push_str(rest);
    out
}

/// Converts a roff man page to GitHub-flavored markdown via pandoc, demoting the
/// man page's `# NAME`/`# OPTIONS`/… sections to `## ` so each generated page
/// can own the `# ` title (the full command invocation).
fn man_to_markdown(man_file: &Path) -> CarbideCliResult<String> {
    let man = std::fs::read_to_string(man_file).with_context(|| {
        format!(
            "while attempting to read man page {} for markdown conversion",
            man_file.display()
        )
    })?;
    // Pandoc can skip roff's conditional Aq definition. Predefine the apostrophe
    // for conversion without depending on the generated preamble's layout.
    let man = format!(".ds Aq \\(aq\n{man}");
    let mut pandoc = pandoc::new();
    pandoc.set_input(pandoc::InputKind::Pipe(man));
    pandoc.set_input_format(pandoc::InputFormat::Other("man".to_string()), Vec::new());
    pandoc.set_output_format(pandoc::OutputFormat::Other("gfm".to_string()), Vec::new());
    // Keep list spacing consistent across Pandoc versions and with Markdown lint.
    pandoc.add_option(pandoc::PandocOption::TabStop(2));
    pandoc.add_option(pandoc::PandocOption::ShiftHeadingLevelBy(1));
    pandoc.set_output(pandoc::OutputKind::Pipe);

    match pandoc.execute() {
        Ok(pandoc::PandocOutput::ToBuffer(markdown)) => Ok(markdown),
        Ok(_) => Err(CarbideCliError::GenericError(format!(
            "pandoc returned non-text output converting man page {}",
            man_file.display()
        ))),
        Err(err) => Err(CarbideCliError::GenericError(format!(
            "while converting man page {} to markdown with pandoc: {err}",
            man_file.display()
        ))),
    }
}

// A clap `StyledStr` rendered to plain text.
fn styled(s: Option<&clap::builder::StyledStr>) -> String {
    s.map(|s| s.to_string()).unwrap_or_default()
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn render_examples(cmd: &Command, path: &[String]) -> Option<String> {
    let help = cmd.get_after_long_help()?.to_string();
    // Copying all of these alternatives at once would undo the earlier ones
    // (extension services replacements, or a multicast limit set then cleared).
    // Give each alternative its own caption and shell block, one option per line.
    const ALTERNATIVES: [[&str; 3]; 2] = [
        [BIN, "instance", "update-extension-services"],
        [BIN, "logical-partition", "set-multicast-limit"],
    ];
    if ALTERNATIVES.iter().any(|alternative| path == alternative) {
        let examples: Vec<_> = help
            .split("\n\n")
            .filter_map(|example| {
                let (caption, command) = example.trim().split_once("\n    $ ")?;
                let command = one_option_per_line(command, path);
                Some(format!("{caption}\n\n```sh\n{command}\n```"))
            })
            .collect();
        return (!examples.is_empty()).then(|| examples.join("\n\n"));
    }

    let commands: Vec<_> = help
        .lines()
        .filter_map(|line| line.trim().strip_prefix("$ "))
        .collect();
    (!commands.is_empty()).then(|| format!("```sh\n{}\n```", commands.join("\n")))
}

/// Breaks a one-line example after the command path, then before each later
/// `--option` outside quotes, with shell continuations aligned after the binary
/// name. Commands that don't contain the path are returned unchanged.
fn one_option_per_line(command: &str, path: &[String]) -> String {
    let subcommands = format!(" {}", path[1..].join(" "));
    let Some(start) = command.find(&subcommands) else {
        return command.to_owned();
    };
    let (head, options) = command.split_at(start + subcommands.len());
    let indent = " ".repeat(BIN.len() + 1);
    // Split points: the space before each `--option` outside quotes. As in a POSIX
    // shell, a backslash escapes the next character outside quotes and inside
    // double quotes, but not inside single quotes.
    let mut quote = None;
    let mut escaped = false;
    let mut splits = Vec::new();
    for (index, c) in options.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (None | Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), _) if c == open => quote = None,
            (None, ' ') if options[index..].starts_with(" --") => splits.push(index),
            _ => {}
        }
    }
    // Anything before the first option (positionals) stays on the first line.
    let first_option = splits.first().copied().unwrap_or(options.len());
    let mut lines = vec![format!("{head}{}", &options[..first_option])];
    for (position, &split) in splits.iter().enumerate() {
        let end = splits.get(position + 1).copied().unwrap_or(options.len());
        lines.push(options[split + 1..end].to_owned());
    }
    lines.join(&format!(" \\\n{indent}"))
}

fn slug(d: CliDomain) -> &'static str {
    match d {
        CliDomain::Hardware => "hardware",
        CliDomain::Network => "network",
        CliDomain::Tenant => "tenant",
        CliDomain::Admin => "admin",
    }
}

fn intro(d: CliDomain) -> &'static str {
    match d {
        CliDomain::Hardware => {
            "Live hardware and lifecycle operations: machines, BMC, DPUs, firmware \
             and component lifecycle, attestation, low-level passthrough (Redfish, \
             MLX), and operator utilities."
        }
        CliDomain::Network => {
            "VPCs, peerings, prefixes, network segments and devices, security groups, \
             IB/NVLink fabric partitions, IP/domain lookups, and resource pools."
        }
        CliDomain::Tenant => {
            "Tenants and tenant keysets, instances and instance types, compute \
             allocations, the declarative `expected-*` inventory, operating systems \
             and OS images, iPXE templates, extension services, and the site explorer."
        }
        CliDomain::Admin => "CLI and system utilities.",
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::{
        BIN, clean_pandoc_markdown, command_tree, format_markdown_links, replace_synopsis,
        uses_clap_synopsis,
    };

    /// Clap's usage line for the command at `path`, which starts with `BIN`.
    fn clap_usage(path: &[String]) -> String {
        let root = command_tree();
        let command = path[1..].iter().fold(&root, |command, name| {
            command
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("`{}` exists in the CLI tree", path.join(" ")))
        });
        command.clone().render_usage().to_string()
    }

    #[test]
    fn alternative_examples_are_separately_copyable() {
        let root = command_tree();
        for (group, command, count, last_ends_with) in [
            (
                "instance",
                "update-extension-services",
                3,
                "--detach-all\n```",
            ),
            (
                "logical-partition",
                "set-multicast-limit",
                3,
                "--clear\n```",
            ),
        ] {
            let path = [BIN, group, command].map(String::from);
            let cmd = root
                .find_subcommand(group)
                .unwrap()
                .find_subcommand(command)
                .unwrap();
            let examples = super::render_examples(cmd, &path).expect("alternative examples");
            let blocks: Vec<_> = examples.split("\n\n").collect();
            let (alternatives, remainder) = blocks.as_chunks::<2>();
            assert!(remainder.is_empty(), "{command}");
            assert_eq!(alternatives.len(), count, "{command}");
            let help = cmd.get_after_long_help().unwrap().to_string();
            for [caption, block] in alternatives {
                let rendered = block
                    .strip_prefix("```sh\n")
                    .unwrap()
                    .strip_suffix("\n```")
                    .unwrap();
                // One option per continued line, aligned after the binary name;
                // joined back, it is the one-line command from --help.
                let continued: Vec<_> = rendered.lines().collect();
                let (last, continuing) = continued.split_last().unwrap();
                assert!(continued.len() > 1, "{command}: {rendered}");
                assert!(
                    continuing.iter().all(|line| line.ends_with(" \\")),
                    "{rendered}"
                );
                assert!(!last.ends_with('\\'), "{rendered}");
                assert!(
                    continued[1..]
                        .iter()
                        .all(|line| line.starts_with("               --")),
                    "{rendered}"
                );
                let rendered = continued
                    .iter()
                    .map(|line| line.trim().trim_end_matches(" \\"))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(rendered.starts_with("nico-admin-cli "), "{command}");
                assert!(
                    help.contains(&format!("{caption}\n    $ {rendered}")),
                    "{command}: {caption}"
                );
            }
            assert!(
                alternatives[count - 1][1].ends_with(last_ends_with),
                "{command}"
            );
        }
    }

    #[test]
    fn options_split_only_outside_quotes() {
        let path = [BIN, "logical-partition", "set-multicast-limit"].map(String::from);
        let command = "nico-admin-cli logical-partition set-multicast-limit POSITIONAL --id 1 \
            --chassis-serial 'example --suffix' --label \"a --b\" --clear";
        assert_eq!(
            super::one_option_per_line(command, &path),
            "nico-admin-cli logical-partition set-multicast-limit POSITIONAL \\\n               \
             --id 1 \\\n               \
             --chassis-serial 'example --suffix' \\\n               --label \"a --b\" \\\n               \
             --clear"
        );
    }

    /// Wrapping only adds line continuations between arguments: a POSIX shell
    /// parses the wrapped example into the same arguments as the original.
    #[test]
    fn wrapped_examples_keep_their_shell_arguments() {
        let path = [BIN, "logical-partition", "set-multicast-limit"].map(String::from);
        let shell_arguments = |command: &str| {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf '%s\\n' {command}"))
                .output()
                .expect("run sh");
            assert!(output.status.success(), "{command}");
            String::from_utf8(output.stdout).unwrap()
        };
        for command in [
            "nico-admin-cli logical-partition set-multicast-limit POSITIONAL --id 1 --clear",
            "nico-admin-cli logical-partition set-multicast-limit --chassis-serial 'a --b' --clear",
            "nico-admin-cli logical-partition set-multicast-limit --chassis-serial \"a --b\" --clear",
            "nico-admin-cli logical-partition set-multicast-limit \
             --chassis-serial \"example \\\" --suffix\" --clear",
            "nico-admin-cli logical-partition set-multicast-limit --chassis-serial a\\ --b --clear",
            "nico-admin-cli logical-partition set-multicast-limit --chassis-serial 'a\\' --rack r",
        ] {
            let wrapped = super::one_option_per_line(command, &path);
            assert_eq!(
                shell_arguments(&wrapped),
                shell_arguments(command),
                "{command}\n{wrapped}"
            );
        }
    }

    #[test]
    fn man_read_error_includes_filename_and_cause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-man-page.1");
        let cause = std::fs::read_to_string(&path).unwrap_err();

        let error = format!("{:#}", super::man_to_markdown(&path).unwrap_err());

        assert!(error.contains("read man page"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains(&cause.to_string()), "{error}");
    }

    #[test]
    #[ignore = "requires pandoc on PATH"]
    fn man_conversion_preserves_apostrophes() {
        let dir = tempfile::tempdir().unwrap();
        let command = clap::Command::new("apostrophes")
            .about("Inspect the server's profiles and the tenant's choices.");
        clap_mangen::generate_to(command, dir.path()).unwrap();
        let path = dir.path().join("apostrophes.1");
        let original = std::fs::read_to_string(&path).unwrap();

        value_scenarios!(run = |prefix: &str| {
            let man = format!("{prefix}{original}");
            std::fs::write(&path, &man).unwrap();

            let markdown = super::man_to_markdown(&path).unwrap();

            assert_eq!(std::fs::read_to_string(&path).unwrap(), man);
            (
                markdown.contains("server's profiles"),
                markdown.contains("tenant's choices"),
            )
        };
            "generated preamble" {
                "" => (true, true),
            }
            "comment before generated preamble" {
                ".\\\" Generated documentation\n" => (true, true),
            }
        );
    }

    #[test]
    fn repository_doc_paths_become_links_in_generated_markdown() {
        let markdown = "See docs/configuration/templated-ipxe-operating-systems.md.";
        assert_eq!(
            format_markdown_links(markdown),
            "See [Templated iPXE Operating Systems](../../../../configuration/templated-ipxe-operating-systems.md)."
        );
    }

    /// Known reference URLs become labeled Markdown links.
    #[test]
    fn bare_urls_become_valid_markdown_links() {
        value_scenarios!(format_markdown_links:
            // Multiple replacements preserve the surrounding prose and punctuation.
            "reference URLs in prose" {
                "See https://docs.rs/duration-str/latest/duration_str/, https://grafana.example.com, https://host:50051, or https://github.com/NVIDIA/infra-controller/blob/main/docs/configuration/tenant_management.md#phone-home." =>
                    "See [duration-str documentation](https://docs.rs/duration-str/latest/duration_str/), [https://grafana.example.com](https://grafana.example.com), [https://host:50051](https://host:50051), or [Phone-home](../../../../configuration/tenant_management.md#phone-home).".to_string(),
            }
            // Parentheses around the issue URL survive its link conversion.
            "parenthesized issue URL" {
                "(https://github.com/dsx-ai-factory/infra-controller/issues/6686)" =>
                    "([issue #6686](https://github.com/dsx-ai-factory/infra-controller/issues/6686))".to_string(),
            }
            // A repository docs URL becomes a relative link, so the page has no bare URL.
            "UFM ownership policy" {
                "https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/configuration/credential-sources.md#ufm-ownership-policy" =>
                    "[UFM Ownership Policy](../../../../configuration/credential-sources.md#ufm-ownership-policy)".to_string(),
            }
        );
    }

    #[test]
    fn pandoc_escapes_are_replaced_with_markdown_code() {
        let markdown = concat!(
            r#"## SYNOPSIS

**nico-admin-cli example** \<**--name**\> \[**--kind**\]

## OPTIONS

**--name** *\<NAME\>* \[default: example\]"#,
            "  \n",
            r#"Name containing \<VALUE\>.\

\
*Possible values:*

- a\|b

An inline \`HostInband\` value and \`mac=\<mac\>\` selector.
"#,
        );

        assert_eq!(
            clean_pandoc_markdown(markdown),
            r#"## SYNOPSIS

```text
nico-admin-cli example <--name> [--kind]
```

## OPTIONS

`--name <NAME> [default: example]`

Name containing `<VALUE>`.

*Possible values:*

- a|b

An inline `HostInband` value and `mac=<mac>` selector.
"#
        );
    }

    #[test]
    fn explicit_usage_replaces_the_man_page_synopsis() {
        let markdown =
            "## NAME\n\nlogs\n\n## SYNOPSIS\n\n```text\nold usage\n```\n\n## DESCRIPTION\n\ntext\n";

        assert_eq!(
            replace_synopsis(markdown, "nico-admin-cli logs --id <ID>"),
            "## NAME\n\nlogs\n\n## SYNOPSIS\n\n```text\nnico-admin-cli logs --id <ID>\n```\n\n## DESCRIPTION\n\ntext\n"
        );
    }

    /// Generated usage must retain the full command path and required token operand.
    #[test]
    fn nic_profile_synopsis_preserves_the_command_path_and_required_version() {
        let path = [BIN, "firmware", "nic", "profile", "update"].map(String::from);

        // Both group pages and the leaf need Clap's complete command path.
        for depth in 3..=path.len() {
            assert!(uses_clap_synopsis(&path[..depth]));
        }
        // Unrelated firmware commands keep the existing man page rendering.
        assert!(!uses_clap_synopsis(
            &[BIN, "firmware", "show"].map(String::from)
        ));
        assert_eq!(
            clap_usage(&path),
            "Usage: nico-admin-cli firmware nic profile update [OPTIONS] --if-version-match <VERSION> <ID>"
        );
    }

    #[test]
    fn machine_states_synopsis_preserves_repeated_optional_ids() {
        let path = [BIN, "machine", "states"].map(String::from);

        assert!(uses_clap_synopsis(&path));
        assert_eq!(
            clap_usage(&path),
            "Usage: nico-admin-cli machine states [OPTIONS] [MACHINE_ID]..."
        );
    }

    #[test]
    fn simple_update_synopsis_preserves_required_bmc_address_and_operands() {
        let path = [BIN, "redfish", "simple-update"].map(String::from);

        assert!(uses_clap_synopsis(&path));
        assert_eq!(
            clap_usage(&path),
            "Usage: nico-admin-cli redfish --address <ADDRESS> simple-update \
             --image-uri <IMAGE_URI> --target <TARGET>"
        );
    }

    #[test]
    fn synopses_preserve_required_option_values() {
        value_scenarios!(run = |(group, command)| {
            let path = [BIN, group, command].map(String::from);
            assert!(uses_clap_synopsis(&path));
            clap_usage(&path)
        };
            "segment and prefix operands" {
                ("network-segment", "add-prefix") => "Usage: nico-admin-cli network-segment add-prefix [OPTIONS] --id <NetworkSegmentId> --prefix <CIDR-prefix>".to_owned(),
            }
            "growth filename operand" {
                ("resource-pool", "grow") => "Usage: nico-admin-cli resource-pool grow <--filename <FILENAME>>".to_owned(),
            }
        );
    }

    #[test]
    fn nvlink_domain_synopses_preserve_value_arguments() {
        value_scenarios!(run = |subcommand| {
            let path = [BIN, "nvlink-domain", subcommand].map(String::from);
            assert!(uses_clap_synopsis(&path));
            clap_usage(&path)
        };
            "required member value and rack group" {
                "create" => "Usage: nico-admin-cli nvlink-domain create [OPTIONS] --member <MEMBERS> <RACK_GROUP_ID>".to_owned(),
            }
            "optional filter is represented by the options section" {
                "show" => "Usage: nico-admin-cli nvlink-domain show [OPTIONS] [ID]".to_owned(),
            }
        );
    }

    #[test]
    fn nvlink_partition_limit_synopses_preserve_ids_and_choices() {
        value_scenarios!(run = |path: [&str; 3]| {
            let path = path.map(String::from);
            assert!(uses_clap_synopsis(&path));
            clap_usage(&path)
        };
            "required ID, exactly one scope and exactly one value" {
                [BIN, "logical-partition", "set-multicast-limit"] => "Usage: nico-admin-cli logical-partition set-multicast-limit \
                    --id <ID> <--rack <RACK>|--chassis-serial <CHASSIS_SERIAL>> \
                    <--limit <LIMIT>|--clear>".to_owned(),
            }
            "required ID and confirmation" {
                [BIN, "nvl-partition", "recreate"] => "Usage: nico-admin-cli nvl-partition recreate --id <ID> --confirm".to_owned(),
            }
        );
    }

    #[test]
    fn reset_synopses_preserve_required_parent_action_and_target_choice() {
        value_scenarios!(run = |subcommand| {
            let path = [BIN, "component-manager", subcommand, "switch"].map(String::from);
            for depth in 3..=path.len() {
                assert!(uses_clap_synopsis(&path[..depth]));
            }
            clap_usage(&path)
        };
            "required action precedes switch and exactly one selector is required" {
                "component-reset" => "Usage: nico-admin-cli component-manager component-reset \
                    --action <ACTION> switch \
                    <--switch-id <SWITCH_IDS>...|--mac-address <MAC_ADDRESSES>...>".to_owned(),
                "get-reset-status" => "Usage: nico-admin-cli component-manager get-reset-status \
                    --action <ACTION> switch \
                    <--switch-id <SWITCH_IDS>...|--mac-address <MAC_ADDRESSES>...>".to_owned(),
            }
        );
    }
}
