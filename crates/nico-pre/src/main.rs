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

#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

//! `nico-pre`: pre-flight checks an Infrastructure Provider runs at each
//! stage of a NICo deployment. One binary; the checklists are subcommands, and
//! a hard link or copy named `nico-pre-<checklist>` runs that checklist directly.

mod catalog;
mod check;
mod checklists;
mod collaterals;
mod derived;
mod derived_values;
mod fill;
#[cfg(test)]
mod fixture;
mod gate;
mod harness;
// The command runner and the secret reader the checklists and `run` share.
mod probe;
mod register;
mod report;
mod run_cmd;
mod secrets;
mod setup_cmd;
// The schema is the foundation; the checklists that read every field fill in behind it.
#[allow(
    dead_code,
    reason = "schema fields are read by checklists that have not landed yet"
)]
mod sitedef;
mod sitedef_template;
mod sizing;
mod sshauth;
mod template;
mod toml_keys;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::check::{ExitCode, Row, RunResult};
use crate::checklists::Checklist;
use crate::register::Register;

#[derive(Parser)]
#[command(
    name = "nico-pre",
    version,
    about = "Pre-flight checks for a NICo site, one checklist per deployment step",
    long_about = "Every checklist first validates the site definition (exit 3 with the offending checks \
                  when it fails), then runs its own checks. Exit 0: every check passed; 1: warnings \
                  only; 2: at least one check blocks; 3: the tool could not run a check."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Step 1: the collaterals against each other and the site definition
    Config(ConfigArgs),
    /// Step 2a: the build host can produce the ISO and the images
    Build(ChecklistArgs),
    /// Step 2b: the staging host can run setup.sh and reach every site controller and BMC
    Stage(StageArgs),
    /// Step 3: each site controller over Redfish, before the control-plane DPU is provisioned
    Host(ChecklistArgs),
    /// Step 4: the fabric from a site controller and its DPU, against the datacenter worksheet
    Fabric(FabricArgs),
    /// Step 5: the Kubernetes cluster before setup.sh
    Platform(ChecklistArgs),
    /// Step 6: NICo as a system after setup.sh, nothing ingested
    Install(ChecklistArgs),
    /// Step 7: ingestion readiness before the first host is approved
    Ingest(IngestArgs),
    /// Parse a site definition and run the gate alone: schema, decisions, rules, arithmetic
    Validate(ValidateArgs),
    /// The decision register: list it, or write the `decisions` section of a site definition
    Decisions(DecisionsArgs),
    /// Write a complete site definition to fill in (--template), or fill one in at the prompt (--fill)
    #[command(name = "site-def")]
    SiteDef(SiteDefArgs),
    /// The check catalogue: every registered check by id, implemented or not
    Checks(ChecksArgs),
    /// Run one command on another host over ssh, as the checklists do: try a host, a jump, a probe
    Run(run_cmd::RunArgs),
    /// Print the tool version
    Version,
}

/// The fabric checklist's arguments: the common ones, and the flag only it has.
#[derive(Args, Clone)]
struct FabricArgs {
    #[command(flatten)]
    common: ChecklistArgs,
    /// Run only the checks of one stage of the bring-up and report the others as deferred:
    /// `dpf-installed` is the DPF registry and the DPU-cluster endpoint, after setup.sh phase 5b and
    /// before Core; `core-installed` is the DHCP path to the NICo API (a relayed DHCP request from
    /// a site controller reaches the DHCP server and its hook reaches the API) and the pods' nodes,
    /// after setup.sh phase 6; `all` is the whole table, those two included.
    /// Without a scope the whole table runs except the `dpf-installed` and `core-installed` checks,
    /// which are deferred. A check named in `--only` that the scope leaves out is an error
    #[arg(long, value_enum)]
    scope: Option<checklists::fabric::Scope>,
}

/// The stage checklist's arguments: the common ones, and the flag `fabric` and `ingest` have too.
#[derive(Args, Clone)]
struct StageArgs {
    #[command(flatten)]
    common: ChecklistArgs,
    /// Run only the checks of one stage of the bring-up and report the others as deferred:
    /// `core-installed` is for after setup.sh phase 6, with Core deployed: the checks that a DHCP
    /// request sent to a managed-host gateway is forwarded to the NICo DHCP server and that this
    /// host reaches the NICo API, and the check that this host reaches each managed-host OOB
    /// gateway, which needs no Core; `all` is the whole table. Without a scope the checks that need
    /// no Core run and the others are deferred. A check named in `--only` that the scope leaves out
    /// is an error
    #[arg(long, value_enum)]
    scope: Option<checklists::stage::Scope>,
}

/// The ingest checklist's arguments: the common ones, and the flag only it and `fabric` have.
#[derive(Args, Clone)]
struct IngestArgs {
    #[command(flatten)]
    common: ChecklistArgs,
    /// Run only the checks made from one vantage point and report the others as deferred; without
    /// a scope the checks that need no host run. `admin-data` is a managed host in the admin
    /// network; `admin-dpu-data` is its DPU; `mh-dpu-oob` is the DPU of a managed host over its OOB
    /// network; `mh-dpu-data` is the DPU of a host in a tenant network; `mh-data` is a host in a
    /// tenant network. The scopes' checks are planned for v2.7. A check named in `--only` that the
    /// run leaves out is an error
    #[arg(long, value_enum)]
    scope: Option<checklists::ingest::Scope>,
}

/// The config checklist's arguments: the common ones, and the flag only it has.
#[derive(Args, Clone)]
struct ConfigArgs {
    #[command(flatten)]
    common: ChecklistArgs,
    /// Print what the config checks compute from the site definition alone (each site
    /// controller's ASN, loopback and control-plane /31, the ASN and loopback pools, every
    /// segment, every service VIP) instead of running the checks. Needs a site definition
    /// the gate accepts; `-o json` prints the same values as a map; writes no result file
    #[arg(long)]
    show_derived: bool,
}

#[derive(Args, Clone)]
struct ChecklistArgs {
    /// Path of the site definition
    #[arg(long = "site-def", value_name = "PATH")]
    site_def: PathBuf,
    /// Output format
    #[arg(short = 'o', long = "output", value_enum, default_value_t = Output::Text)]
    output: Output,
    /// Columns for the text report; default: `COLUMNS` from the environment, else 100.
    /// Widths below the report's floor are raised to it, and a check id longer than the
    /// line keeps its own line, the observation below it
    #[arg(long, value_name = "COLS")]
    width: Option<usize>,
    /// Text report: passed and skipped checks as full paragraphs too
    #[arg(short, long)]
    verbose: bool,
    /// Run only these check ids (comma-separated). The gate still runs first: its rows are shown
    /// only when it blocks the run
    #[arg(long, value_delimiter = ',', value_name = "ID")]
    only: Vec<String>,
    /// Skip these check ids (comma-separated); the gate always runs
    #[arg(long, value_delimiter = ',', value_name = "ID")]
    skip: Vec<String>,
    /// Directory for the raw material behind checks. Only checks that keep evidence
    /// write there; none of the implemented checks does yet, so it stays empty.
    #[arg(long, value_name = "DIR")]
    evidence: Option<PathBuf>,
    /// Where the result file goes; default: the site definition's `results`
    #[arg(long, value_name = "DIR")]
    results: Option<PathBuf>,
    /// A sizing table to judge the control plane by, instead of the built-in `register/sizing.yaml`
    #[arg(long, value_name = "PATH")]
    sizing_table: Option<PathBuf>,
    #[command(flatten)]
    ssh: probe::SshOptions,
}

#[derive(Args, Clone)]
struct ValidateArgs {
    /// Path of the site definition
    #[arg(long = "site-def", value_name = "PATH")]
    site_def: PathBuf,
    /// Output format
    #[arg(short = 'o', long = "output", value_enum, default_value_t = Output::Text)]
    output: Output,
    /// Columns for the text report; default: `COLUMNS` from the environment, else 100.
    /// Widths below the report's floor are raised to it, and a check id longer than the
    /// line keeps its own line, the observation below it
    #[arg(long, value_name = "COLS")]
    width: Option<usize>,
    /// Text report: passed and skipped checks as full paragraphs too
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Args, Clone)]
struct DecisionsArgs {
    /// Write the `decisions` section instead of listing the register
    #[arg(long)]
    template: bool,
    /// Carry this site definition's current decisions into the template
    #[arg(long = "site-def", value_name = "PATH")]
    site_def: Option<PathBuf>,
}

#[derive(Args, Clone)]
struct SiteDefArgs {
    /// Write the template to stdout: every key with its meaning, REQUIRED where a value is due
    #[arg(long, conflicts_with = "fill")]
    template: bool,
    /// Carry this site definition's values into the fresh template
    #[arg(long = "site-def", value_name = "PATH", requires = "template")]
    site_def: Option<PathBuf>,
    /// Experimental: answer every REQUIRED of this file at the prompt, saved in place as you
    /// go. When the file does not exist it asks `Create it from the template? [y/N]` and writes
    /// the template only on yes (anything else writes nothing and exits 3); refreshes a file from
    /// an older schema, keeping the original beside it. Needs a terminal on stdin. Validation is
    /// the separate `validate` step.
    #[arg(long, value_name = "PATH")]
    fill: Option<PathBuf>,
    /// Columns the prompts wrap at; default: `COLUMNS` from the environment, else 100
    #[arg(long, value_name = "COLS", requires = "fill")]
    width: Option<usize>,
}

#[derive(Args, Clone)]
struct ChecksArgs {
    /// Output format: a text list, or the Markdown of CHECKS.md
    #[arg(long, value_enum, default_value_t = CatalogFormat::Text)]
    format: CatalogFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CatalogFormat {
    Text,
    Md,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Output {
    /// The report: what needs attention as paragraphs, what passed as one line each
    Text,
    /// One row per check with the expected, observed and fix columns
    Table,
    Json,
}

/// The text report's layout: `--width`, else `COLUMNS`, else 100 columns. An explicit
/// width below the renderer's floor is raised to it there; a `COLUMNS` of 0 is no width.
fn layout(width: Option<usize>, verbose: bool) -> report::Layout {
    let width = width
        .or_else(|| {
            std::env::var("COLUMNS")
                .ok()?
                .trim()
                .parse()
                .ok()
                .filter(|w| *w > 0)
        })
        .unwrap_or(100);
    report::Layout { width, verbose }
}

fn main() -> std::process::ExitCode {
    // `ssh` starts this program to ask it for a password (`SSH_ASKPASS`); the runner marks that
    // one `ssh` with the value. Answer and end, before anything else.
    if let Some(file) = std::env::var_os(sshauth::HELPER_FILE) {
        return sshauth::askpass(
            std::env::args_os().nth(1).as_deref(),
            &file,
            std::env::var_os(sshauth::HELPER_FOR).as_deref(),
        );
    }
    // A usage error is a tool failure (3), not "a check blocks" (2), which clap's own
    // exit status would say; help and version output stay exit 0.
    let cli = match Cli::try_parse_from(expand_alias(std::env::args_os())) {
        Ok(cli) => cli,
        Err(e) => {
            let shown = e.print().is_ok();
            return std::process::ExitCode::from(if e.use_stderr() || !shown {
                ExitCode::ToolFailure.code()
            } else {
                ExitCode::Pass.code()
            });
        }
    };
    let code = match cli.command {
        Command::Config(a) if a.show_derived => show_derived(&a.common),
        Command::Config(a) => run_checklist(Checklist::Config, &a.common),
        Command::Build(a) => run_checklist(Checklist::Build, &a),
        Command::Stage(a) => {
            checklists::stage::configure_scope(a.scope);
            run_checklist(Checklist::Stage, &a.common)
        }
        Command::Host(a) => run_checklist(Checklist::Host, &a),
        Command::Fabric(a) => {
            checklists::fabric::configure_scope(a.scope);
            run_checklist(Checklist::Fabric, &a.common)
        }
        Command::Platform(a) => run_checklist(Checklist::Platform, &a),
        Command::Install(a) => run_checklist(Checklist::Install, &a),
        Command::Ingest(a) => {
            checklists::ingest::configure_scope(a.scope);
            run_checklist(Checklist::Ingest, &a.common)
        }
        Command::Validate(a) => validate(&a),
        Command::Decisions(a) => decisions(&a),
        Command::SiteDef(a) => site_def_template(&a),
        Command::Checks(a) => {
            print!(
                "{}",
                match a.format {
                    CatalogFormat::Text => catalog::text(),
                    CatalogFormat::Md => catalog::markdown(),
                }
            );
            ExitCode::Pass
        }
        Command::Run(a) => {
            let cwd = std::env::current_dir().unwrap_or_default();
            run_cmd::execute(
                &a,
                &a.runner(),
                &|name| std::env::var(name).ok(),
                &cwd,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            )
        }
        Command::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            ExitCode::Pass
        }
    };
    std::process::ExitCode::from(code.code())
}

/// `nico-pre-config ...` behaves as `nico-pre config ...`.
fn expand_alias(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.collect();
    let checklist = args
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|f| f.to_str())
        .and_then(|f| f.strip_prefix("nico-pre-"))
        .and_then(Checklist::from_name);
    if let Some(checklist) = checklist {
        args.insert(1, OsString::from(checklist.name()));
    }
    args
}

fn run_checklist(checklist: Checklist, args: &ChecklistArgs) -> ExitCode {
    let started = Utc::now();
    probe::configure(args.ssh.runner());
    let reg = Register::builtin();
    let (site, rows, gate_blocked, results_dir) = match sitedef::load(&args.site_def) {
        Err(e) => (
            String::from("?"),
            vec![Row::fail(
                "sitedef.schema",
                "a site definition that parses with no unknown keys",
                format!("{e:#}"),
            )],
            true,
            args.results.clone(),
        ),
        Ok(sd) => {
            let mut rows = gate::run(&sd, reg);
            let blocked = check::blocks(&rows);
            // A gate that passes is the precondition of the run, not part of what `--only` asked
            // for: its rows are shown when it blocks, and left out when it does not.
            // A warning does not block, but it still sets the degraded exit status, so only the
            // rows that passed are left out.
            if !blocked && !args.only.is_empty() {
                rows.retain(|r| r.status != check::Status::Pass);
            }
            if !blocked {
                // The override shapes checklist rows only, so it is read once the gate has
                // had its say: a missing site definition reports `sitedef.schema` first. A
                // table that does not load is a tool failure recorded like any other: an
                // error row in the result file and the chosen output (status 3 follows from
                // it), and the checklist does not run against the built-in table instead.
                let sizing_failure = args.sizing_table.as_deref().and_then(|path| {
                    sizing::load_override(path).err().map(|e| {
                        Row::error(
                            "sizing.table",
                            "a sizing table that loads (--sizing-table)",
                            format!("{}: {e:#}", path.display()),
                        )
                        .with_fix("correct the file, or run without --sizing-table")
                    })
                });
                match sizing_failure {
                    Some(row) => rows.push(row),
                    None => {
                        let decisions = gate::effective_decisions(&sd, reg);
                        let ctx = harness::Ctx {
                            sd: &sd,
                            site_def_path: &args.site_def,
                            decisions: &decisions,
                            evidence: args.evidence.as_deref(),
                        };
                        rows.extend(checklist.run(&ctx, &args.only, &args.skip));
                    }
                }
            }
            let dir = args
                .results
                .clone()
                .unwrap_or_else(|| sd.results_dir(&args.site_def));
            (sd.site.name, rows, blocked, Some(dir))
        }
    };
    let mut result = RunResult::new(checklist.name(), &site, rows).started_at(started);
    // The saved file records the status of the run it describes: the rows' worst, or 3
    // when the gate blocked. A failed write then raises the process status to 3 as well,
    // since a caller must not take the run as recorded.
    let exit = if gate_blocked {
        ExitCode::ToolFailure
    } else {
        result.exit_code()
    };
    result = result.with_exit(exit);
    let mut exit = exit;
    if let Some(dir) = results_dir
        && let Err(e) = write_result(&dir, &result)
    {
        eprintln!("nico-pre: result file not written: {e:#}");
        exit = ExitCode::ToolFailure;
        result = result.with_exit(exit);
    }

    match args.output {
        Output::Text => print!(
            "{}",
            report::text(&result, &layout(args.width, args.verbose))
        ),
        Output::Table => print!("{}", report::table(&result)),
        Output::Json => match report::json(&result) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("nico-pre: {e:#}");
                return ExitCode::ToolFailure;
            }
        },
    }

    exit
}

/// Writes the result as `<checklist>-<UTC stamp>.json`, never over an earlier run: a
/// second run in the same second gets a `-1`, `-2`, ... suffix.
fn write_result(dir: &Path, result: &RunResult) -> eyre::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let json = report::json(result)?;
    // Written whole to a temporary name first, then published under the result name by a
    // hard link, which fails rather than replaces when an earlier run holds that name: a
    // reader never sees a partial file under a valid result name.
    // The temporary name is created exclusively and written through its own handle, so a
    // pre-planted file or symlink of the same name in a shared directory is refused, not
    // followed.
    let tmp = {
        use std::io::Write as _;
        let mut attempt = 0u32;
        loop {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let candidate = dir.join(format!(
                ".{}-{stamp}-{}-{nanos}-{attempt}.json.tmp",
                result.checklist,
                std::process::id()
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600); // a result names hosts and addresses; owner-only
            }
            match options.open(&candidate) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(json.as_bytes()) {
                        drop(f);
                        std::fs::remove_file(&candidate).ok();
                        return Err(e.into());
                    }
                    break candidate;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                    attempt += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    let published = (0..1000u32).find_map(|n| {
        let name = if n == 0 {
            format!("{}-{stamp}.json", result.checklist)
        } else {
            format!("{}-{stamp}-{n}.json", result.checklist)
        };
        let path = dir.join(name);
        match std::fs::hard_link(&tmp, &path) {
            Ok(()) => Some(Ok(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
            // A file system without hard links: the result is written again under the
            // final name, created exclusively. A reader there may see the file during the
            // one write, the price of a fallback that still never replaces a result.
            Err(_) => match write_exclusive(&path, json.as_bytes()) {
                Ok(true) => Some(Ok(path)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            },
        }
    });
    std::fs::remove_file(&tmp).ok();
    match published {
        Some(Ok(path)) => Ok(path),
        Some(Err(e)) => Err(e.into()),
        None => {
            eyre::bail!(
                "a thousand result files already carry {stamp} in {}",
                dir.display()
            );
        }
    }
}

/// Publishes a result where hard links are unavailable: `path` is created exclusively
/// (false when it already exists) and the bytes go through that handle. There is no
/// portable way to publish a complete file under a name that must not be replaced without
/// a link, so a reader may see the file during the write; nothing is left behind on error.
fn write_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        std::fs::remove_file(path).ok();
        return Err(e);
    }
    Ok(true)
}

/// `config --show-derived`: the gate first, as every checklist; then the derived values in
/// place of the checks. Nothing is written.
fn show_derived(args: &ChecklistArgs) -> ExitCode {
    let reg = Register::builtin();
    let sd = match sitedef::load(&args.site_def) {
        Ok(sd) => sd,
        Err(e) => {
            eprintln!("nico-pre: {e:#}");
            return ExitCode::ToolFailure;
        }
    };
    let rows = gate::run(&sd, reg);
    if check::blocks(&rows) {
        let result = RunResult::new("config", &sd.site.name, rows).with_exit(ExitCode::ToolFailure);
        print!(
            "{}",
            report::text(&result, &layout(args.width, args.verbose))
        );
        return ExitCode::ToolFailure;
    }
    let decisions = gate::effective_decisions(&sd, reg);
    let control_plane_dpu = !decisions
        .values
        .get("dpu-in-the-site-controllers")
        .is_some_and(|v| v.iter().any(|o| o.eq_ignore_ascii_case("no DPU")));
    let derived = derived_values::derive(&sd, control_plane_dpu);
    match args.output {
        Output::Json => match derived_values::json(&derived) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("nico-pre: {e:#}");
                return ExitCode::ToolFailure;
            }
        },
        Output::Text | Output::Table => print!("{}", derived_values::text(&derived)),
    }
    ExitCode::Pass
}

/// The site-definition gate on its own: exit 0 when the file is usable by
/// every checklist, 3 when it is not. Writes no result file.
fn validate(args: &ValidateArgs) -> ExitCode {
    let started = Utc::now();
    let reg = Register::builtin();
    let (site, rows) = match sitedef::load(&args.site_def) {
        Err(e) => (
            String::from("?"),
            vec![Row::fail(
                "sitedef.schema",
                "a site definition that parses with no unknown keys",
                format!("{e:#}"),
            )],
        ),
        Ok(sd) => {
            let rows = gate::run(&sd, reg);
            (sd.site.name, rows)
        }
    };
    let blocked = check::blocks(&rows);
    let exit = if blocked {
        ExitCode::ToolFailure
    } else {
        ExitCode::Pass
    };
    let result = RunResult::new("validate", &site, rows)
        .started_at(started)
        .with_exit(exit);
    match args.output {
        Output::Text => {
            let layout = layout(args.width, args.verbose);
            print!("{}", report::text(&result, &layout));
            // What the file leaves to defaults and rules, after the rows: not failures.
            if let Some(summary) = std::fs::read_to_string(&args.site_def)
                .ok()
                .and_then(|text| fill::assumed_summary(&text, reg, layout.width))
            {
                print!("\n{summary}");
            }
        }
        Output::Table => print!("{}", report::table(&result)),
        Output::Json => match report::json(&result) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("nico-pre: {e:#}");
                return ExitCode::ToolFailure;
            }
        },
    }
    exit
}

fn decisions(args: &DecisionsArgs) -> ExitCode {
    let reg = Register::builtin();
    if !args.template {
        print!("{}", template::register_table(reg));
        return ExitCode::Pass;
    }
    let current = match &args.site_def {
        None => indexmap::IndexMap::new(),
        Some(path) => match sitedef::load(path) {
            Ok(sd) => sd.decisions,
            Err(e) => {
                eprintln!("nico-pre: {e:#}");
                return ExitCode::ToolFailure;
            }
        },
    };
    print!("{}", template::decisions_section(&current, reg));
    ExitCode::Pass
}

/// `nico-pre site-def --template`: the whole file to fill in, on stdout; with `--site-def`,
/// an existing definition's values carried into it.
fn site_def_template(args: &SiteDefArgs) -> ExitCode {
    let reg = Register::builtin();
    if let Some(path) = &args.fill {
        use std::io::IsTerminal as _;
        if !std::io::stdin().is_terminal() {
            eprintln!("nico-pre: site-def --fill asks at the prompt and needs a terminal on stdin");
            return ExitCode::ToolFailure;
        }
        let width = layout(args.width, false).width;
        let mut input = std::io::stdin().lock();
        let mut out = std::io::stdout().lock();
        return match fill::run(path, reg, width, &mut input, &mut out) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("nico-pre: {e:#}");
                ExitCode::ToolFailure
            }
        };
    }
    if !args.template {
        eprintln!(
            "nico-pre: site-def writes a template (--template) or fills one in (--fill <PATH>)"
        );
        return ExitCode::ToolFailure;
    }
    let (existing, decisions) = match &args.site_def {
        None => (None, indexmap::IndexMap::new()),
        Some(path) => {
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("nico-pre: reading {}: {e}", path.display());
                    return ExitCode::ToolFailure;
                }
            };
            // The values are carried as written, so a file that does not parse yet (one
            // still being filled in) can be re-templated; its decisions are read on their
            // own, so none it states is lost.
            let value: serde_yaml::Value = match sitedef_template::carried(&text) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("nico-pre: {} is not yaml: {e}", path.display());
                    return ExitCode::ToolFailure;
                }
            };
            // A document that is no mapping has no site-definition keys to carry: a fresh
            // template would be written as if the file had been refreshed.
            if !value.is_mapping() {
                eprintln!(
                    "nico-pre: {} is not a site definition: the document is not a mapping",
                    path.display()
                );
                return ExitCode::ToolFailure;
            }
            let decisions = match sitedef::decisions_of(&value) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("nico-pre: {}: {e:#}", path.display());
                    return ExitCode::ToolFailure;
                }
            };
            (Some(value), decisions)
        }
    };
    // A full filesystem or a closed pipe is a tool failure with its cause, not a panic
    // that leaves a partial file behind unexplained.
    let text = sitedef_template::site_def(existing.as_ref(), &decisions, reg);
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        eprintln!("nico-pre: writing the template: {e}");
        return ExitCode::ToolFailure;
    }
    ExitCode::Pass
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--scope` is a flag of `fabric` and `ingest`; on `fabric` it takes `dpf-installed`,
    /// `core-installed` or `all`, and is optional.
    #[test]
    fn scope_is_a_fabric_flag() {
        use checklists::fabric::Scope;
        let parse = |args: &[&str]| {
            let mut argv = vec!["nico-pre"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv)
        };
        let scope = |args: &[&str]| match parse(args).expect("parses").command {
            Command::Fabric(a) => a.scope,
            _ => panic!("not fabric"),
        };
        assert_eq!(scope(&["fabric", "--site-def", "s.yaml"]), None);
        assert_eq!(
            scope(&["fabric", "--site-def", "s.yaml", "--scope", "dpf-installed"]),
            Some(Scope::DpfInstalled)
        );
        assert_eq!(
            scope(&[
                "fabric",
                "--site-def",
                "s.yaml",
                "--scope",
                "core-installed"
            ]),
            Some(Scope::CoreInstalled)
        );
        assert_eq!(
            scope(&["fabric", "--site-def", "s.yaml", "--scope", "all"]),
            Some(Scope::All)
        );
        // The scopes that ran the probes from the staging host are gone.
        for gone in ["services", "pre-dpu"] {
            assert!(parse(&["fabric", "--site-def", "s.yaml", "--scope", gone]).is_err());
        }
        let err = parse(&["fabric", "--site-def", "s.yaml", "--scope", "underlay"])
            .err()
            .expect("refused");
        assert!(
            ["dpf-installed", "core-installed", "all"]
                .iter()
                .all(|v| err.to_string().contains(v)),
            "{err}"
        );
        assert!(parse(&["config", "--site-def", "s.yaml", "--scope", "services"]).is_err());
    }

    /// The publish path without hard links: the name is taken exclusively with the content,
    /// and a name already in use is reported, not replaced.
    #[test]
    fn write_exclusive_publishes_once_per_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        assert!(write_exclusive(&path, b"{}").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert!(!write_exclusive(&path, b"[]").unwrap(), "the name is taken");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    /// A sizing table that does not load is an error row in the result file and the
    /// output, with status 3, and the checklist does not run: not a run that ends before
    /// anything is written.
    #[test]
    fn a_sizing_table_that_does_not_load_is_recorded() {
        let ex = crate::fixture::Example::new();
        let results = tempfile::tempdir().unwrap();
        let args = ChecklistArgs {
            site_def: ex.path("site-def.yaml"),
            output: Output::Json,
            width: None,
            verbose: false,
            only: Vec::new(),
            skip: Vec::new(),
            evidence: None,
            results: Some(results.path().to_path_buf()),
            sizing_table: Some(results.path().join("missing.yaml")),
            ssh: probe::SshOptions::default(),
        };
        let exit = run_checklist(Checklist::from_name("config").unwrap(), &args);
        assert_eq!(exit, ExitCode::ToolFailure);
        let file = std::fs::read_dir(results.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "json"))
            .expect("a result file");
        let json = std::fs::read_to_string(file.path()).unwrap();
        assert!(
            json.contains("\"sizing.table\"") && json.contains("missing.yaml"),
            "{json}"
        );
        assert!(
            !json.contains("config.consistency.pools"),
            "the checklist did not run: {json}"
        );
    }

    #[test]
    fn checklist_alias_in_argv0_selects_the_checklist() {
        let cases: &[(&str, &[&str])] = &[
            (
                "/usr/local/bin/nico-pre-config",
                &[
                    "/usr/local/bin/nico-pre-config",
                    "config",
                    "--site-def",
                    "x",
                ],
            ),
            ("nico-pre", &["nico-pre", "--site-def", "x"]),
            ("nico-pre-unknown", &["nico-pre-unknown", "--site-def", "x"]),
        ];
        for (argv0, expected) in cases {
            let got = expand_alias([argv0, "--site-def", "x"].into_iter().map(OsString::from));
            let expected: Vec<OsString> = expected.iter().map(OsString::from).collect();
            assert_eq!(got, expected, "{argv0}");
        }
    }

    /// The result file of a `config` run over the example, with `only` as `--only` and the site
    /// name as the site definition states it.
    fn config_result(only: &[&str], site_name: &str) -> String {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "name: site1",
            &format!("name: {site_name}"),
        );
        let results = tempfile::tempdir().unwrap();
        let args = ChecklistArgs {
            site_def: ex.path("site-def.yaml"),
            output: Output::Json,
            width: None,
            verbose: false,
            only: only.iter().map(|s| s.to_string()).collect(),
            skip: Vec::new(),
            evidence: None,
            results: Some(results.path().to_path_buf()),
            sizing_table: None,
            ssh: probe::SshOptions::default(),
        };
        run_checklist(Checklist::from_name("config").unwrap(), &args);
        let file = std::fs::read_dir(results.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "json"))
            .expect("a result file");
        std::fs::read_to_string(file.path()).unwrap()
    }

    /// With `--only` a gate that passes is not in the result; without it, it is; a gate that
    /// blocks the run is shown either way.
    #[test]
    fn only_leaves_out_a_gate_that_passes() {
        let named = config_result(&["config.consistency.pools"], "site1");
        assert!(named.contains("\"config.consistency.pools\""), "{named}");
        assert!(!named.contains("\"sitedef."), "{named}");

        let all = config_result(&[], "site1");
        assert!(all.contains("\"sitedef.site.name\""), "{all}");

        let blocked = config_result(&["config.consistency.pools"], "'bad name'");
        assert!(blocked.contains("\"sitedef.site.name\""), "{blocked}");
        assert!(
            !blocked.contains("\"config.consistency.pools\""),
            "the checklist did not run: {blocked}"
        );
    }

    /// `ingest` takes `--scope` too, with its own five vantage points and not `fabric`'s stages.
    #[test]
    fn ingest_takes_its_own_scopes() {
        use checklists::ingest::Scope;
        let parse = |args: &[&str]| {
            let mut argv = vec!["nico-pre"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv)
        };
        let scope = |name: &str| match parse(&["ingest", "--site-def", "s.yaml", "--scope", name])
            .expect("parses")
            .command
        {
            Command::Ingest(a) => a.scope,
            _ => panic!("not ingest"),
        };
        for s in [
            Scope::AdminData,
            Scope::AdminDpuData,
            Scope::MhDpuOob,
            Scope::MhDpuData,
            Scope::MhData,
        ] {
            assert_eq!(scope(s.name()), Some(s));
        }
        match parse(&["ingest", "--site-def", "s.yaml"])
            .expect("parses")
            .command
        {
            Command::Ingest(a) => assert_eq!(a.scope, None),
            _ => panic!("not ingest"),
        }
        assert!(parse(&["ingest", "--site-def", "s.yaml", "--scope", "services"]).is_err());
        assert!(parse(&["ingest", "--site-def", "s.yaml", "--scope", "all"]).is_err());
        assert!(parse(&["fabric", "--site-def", "s.yaml", "--scope", "admin-data"]).is_err());
    }
}
