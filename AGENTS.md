# AGENTS.md

NVIDIA Infra Controller (NICo) provides site-local, zero-trust bare-metal
lifecycle management through Rust and Go APIs, with DPU-enforced isolation.
It handles inventory, Redfish management, hardware testing and firmware, IP/DNS,
power control, provisioning, wiping, release, and trust during Tenant switching.
APIs, configurations, and features may change between releases. See the
[architecture](docs/architecture/overview.md) for component responsibilities. Use
[dsx-ai-factory/infra-controller](https://github.com/dsx-ai-factory/infra-controller)
for repository, PR, issue, and source links.

## Scope and precedence

Follow the user's requested outcome and applicable instructions. Read the nearest
`AGENTS.md` for each affected component and the relevant sections of
[STYLE_GUIDE.md](STYLE_GUIDE.md) before changing Rust, Go, or protobuf code.
For files under `rest-api/`, [REST API guidance](rest-api/AGENTS.md) takes
precedence wherever it conflicts with this guide.
Explicit exceptions here, including test selection below, narrow the style guide.
For repository conventions, follow `STYLE_GUIDE.md` over conflicting user-global
`AGENTS.md` guidance. Explicit task instructions still take precedence, except
over [pull request scope](#pull-request-scope).

Follow [Engineering Guidelines](CONTRIBUTING.md#engineering-guidelines) for scope,
evidence, and verification. When implementing review feedback, follow
[reuse before adding code](CONTRIBUTING.md#reuse-before-adding-code). Before
adding a guard or fallback, trace the input from its boundary. If that boundary
already rejects it, preserve the rejection there. Preserve others' work. Do not edit any
`AGENTS.md` file or `STYLE_GUIDE.md` unless the user requests those changes.
Never commit secrets or local environment files; keep local secrets in
gitignored `.local_envrc` and follow [secret scanning](CONTRIBUTING.md#secret-scanning).

When creating a commit, use the [human contributor's Git identity](CONTRIBUTING.md#ai-submitted-pull-requests).
Omit AI agents from `Co-authored-by` trailers in commit messages and PR
descriptions, which become squash commit messages.

When asked to update agent guidance, add only durable repository constraints or
required workflows that apply beyond a single PR. A review incident may reveal
such a constraint; record the general rule, not the incident. State its scope,
action, and consequence, backed by code, CI, a contract, or a documented
maintainer decision. Keep PR narratives, review disputes, and PR-specific
workarounds or exceptions in the relevant PR or issue, not in `AGENTS.md`.
Keep component-only rules with the component and shared rules here; link
canonical procedures instead of repeating them.

## Pull request scope

Review, not writing code, is the slowest step in landing a change here, and no
reviewer covers more than two of these domains in depth. A pull request may touch
at most two of them:

| Domain | Expertise | Current paths |
| --- | --- | --- |
| Core | Machine and network lifecycle state machines, gRPC handlers, the API server, and its database queries | `crates/state-controller*/`, `crates/*-controller/` except rack management's, `crates/api/`, `crates/api-core/`, `crates/firmware/`, `crates/dpa*/`, `crates/mockdpa/`, `crates/api-db/` except `migrations/` |
| Database schema | Schema design and migrations | `crates/api-db/migrations/` |
| Admin web UI | The server-rendered admin UI | `crates/api-web/` |
| REST API | The Go REST services and their OpenAPI contracts | `rest-api/` |
| Host and DPU agents | Software that runs on managed hosts and DPUs | `crates/scout/`, `crates/agent/`, `crates/dpu-*/`, `crates/fmds/`, `crates/dhcp-server/`, `bluefield/` |
| DPF | DPU provisioning through the DOCA Platform Framework | `crates/dpf/` |
| Rack management | Rack-scale hardware: power shelves, switches, NVLink, and RMS | `crates/rack*/`, `crates/power-shelf-controller/`, `crates/switch-controller/`, `crates/nvlink-*/`, `crates/libnmx*/`, `crates/nmx*/`, `crates/rms-*/` |
| BMC and out-of-band management | Redfish, IPMI, BMC drivers, out-of-band discovery, and the serial console | `crates/redfish/`, `crates/bmc-*/`, `crates/ipmi/`, `crates/ssh-console*/`, `crates/site-explorer/`, `crates/preingestion-manager/` |
| PXE and boot artifacts | Network boot: iPXE scripts and boot images | `pxe/`, `crates/pxe/`, `crates/ipxe-renderer/` |
| Helm and deployment | Helm charts and deployment prerequisites | `helm/`, `helm-prereqs/` |
| CI and build toolchain | CI workflows, build containers, the toolchain, and dependency choices | `.github/`, `dev/docker/`, top-level `Makefile*`, `rust-toolchain.toml`, `lints/`, `include/`, every `Cargo.toml`, `Cargo.lock` |
| Documentation | Operator documentation and the docs site | `docs/`, `fern/`, `book/` |

Each domain is an area of review expertise; the paths show where it applies
today. File patterns take precedence over directories: a `Cargo.toml` under
`crates/api-core/` counts toward CI and build, not Core. Protobuf definitions in
`crates/rpc/` and tests in `tests/` count toward no domain: every reviewer reads
the protobufs, and tests belong with the code they exercise.

The table cannot list every path. For a path it does not list, or a case it does
not settle, apply its purpose: one reviewer should be able to review the whole
pull request in depth. Count an unlisted path toward the domain whose expertise
reviewing it requires, or toward no domain if any reviewer could judge it. This
settles gaps in the table; it never permits more than two domains. Add a domain
only when a new area of expertise appears; a new crate in an existing area needs
no edit here.

A new workspace crate or top-level directory almost always belongs to an
existing domain. When a change adds one, judge where it fits from its intended
scope and from authorship: who maintains the code around it, and where the
change author's other commits land. Raise it with the author only when no domain
fits; the author should then add a domain to the table. Be hesitant but not
stubborn about that: the goal is neither a sprawl of domains nor code reviewed
without the relevant experts.

- Plan the pull requests before writing code. When a feature spans more than two
  domains, split it into separate pull requests and give the author the planned
  series before starting.
- Separate commits in one pull request do not satisfy this limit. The reviewer
  still receives every domain at once.
- Each pull request must build, pass CI, and leave `main` releasable on its own.
  Land providers before their consumers, such as a schema before the code that
  reads it, and stack pull requests when a later one needs an earlier one's code.
- Link related pull requests in the description: the other parts of the split
  and any other in-flight work that bears on this one. When a provider lands
  ahead of its consumer, this replaces STYLE_GUIDE.md's advice to land an API
  with its caller. That exception applies only when the consumer is already
  planned and usually already written; it does not permit landing code with no
  planned consumer.
- Documentation for a code change goes in its own pull request. Link it from the
  code pull request, or state that the change needs none. A code pull request
  that links its documentation pull request is complete; this replaces
  CONTRIBUTING.md's advice to keep documentation in sync within the same change,
  and the [documentation review](#documentation-review) checks apply to the
  documentation pull request.
- Generated files count toward the domain of the source that produces them.
- A purely mechanical change counts toward no domain when it applies the same
  edit across the repository, such as a copyright header, string, or typo fix,
  or a fix for a newly enabled lint. It must change no behavior, be the only
  change in the pull request apart from enabling that lint, and be reviewable by
  anyone without domain knowledge. A change that needs judgment at any site is
  not mechanical.
- The limit holds when the author asks for a single pull request. Explain the
  limit, propose the split, and do not open a pull request that exceeds it.

## Find the authoritative source

- Rust implementations: `crates/`; package names, descriptions, and dependencies:
  the workspace and individual `Cargo.toml` files. Directory and package names
  can differ (`crates/api/` is `nico-api`); check before using `cargo -p`.
- Rust toolchain: `rust-toolchain.toml`; formatting/custom-lint nightly:
  `Makefile.toml`. Go version: the applicable `go.mod`.
- Core uses Tokio, Tonic with Rustls/aws_lc_rs, Axum, SQLx, OpenTelemetry,
  structured logfmt Tracing, and protobuf. See `Cargo.toml` for versions and
  compatibility constraints, including the Axum pin.
- Build, packaging, and shared tasks: `Makefile*.toml` and `include/`; CI:
  `.github/workflows/ci.yaml`; custom Clippy lints: `lints/`.
- Helm charts: `helm/`; local tools, test configs, and certificates: `dev/`; DPU
  components: `bluefield/`; boot artifacts: `pxe/`; mdBook content: `book/`.
- REST commands and conventions: [rest-api/AGENTS.md](rest-api/AGENTS.md).
- CLI help/reference generation: [crates/admin-cli/AGENTS.md](crates/admin-cli/AGENTS.md).
- Operator documentation: `docs/`, with navigation in `docs/index.yml` and Fern
  configuration in `fern/`. See [development setup](docs/development.md) for prerequisites.

## Build, test, and lint

Install `cargo-make` with `cargo install cargo-make`. Use the task definitions and
[verification guidance](CONTRIBUTING.md#verification) for prerequisites, scope,
and reporting results. Core workflows primarily use cargo-make; use direct Cargo
commands where listed below. REST workflows use the top-level or `rest-api/`
Makefiles.

| Purpose | Command |
| --- | --- |
| Debug or release Rust build | `cargo build` / `cargo build --release` |
| Admin CLI build | `cargo make build-cli` |
| All Rust tests | `cargo test` |
| Rust tests, with debug prerequisites | `cargo make correctly-execute-tests` |
| Focused Rust test after prerequisite setup | `cargo test -p <package> <test-filter>` |
| Full local Core verification | `cargo make pre-commit-verify` |
| Workspace lint, format, and dependency checks | `cargo make pre-commit-verify-workspace` |
| Core release artifacts and tests | `cargo make build-and-test-release-container-services` |
| Format using the CI rustfmt options | `cargo make format-nightly` |
| Format with stable rustfmt | `cargo fmt --all` |
| Check formatting | `cargo make check-format-nightly` |
| Clippy / custom lints | `cargo make clippy` / `cargo make carbide-lints` |
| Event identity / metric catalogue | `cargo make check-event-names` / `cargo make check-metric-docs` |
| Dependencies / licenses / bans | `cargo make check-workspace-deps` / `cargo make check-licenses` / `cargo make check-bans` |
| Optional independent default-feature package builds | `cargo make check-isolated-package-builds` |

Clippy treats warnings as errors. `make help` lists top-level entrypoints,
including `make core/check-isolated-package-builds`. REST uses `make rest-build`,
`make rest-test`, `make rest-lint`, `make rest-fmt`, `make rest-helm-lint`,
`make rest-docker-build-local`, `make rest-kind-reset`, or `make rest-api/<target>`.
Run Go service tests through the module-specific Make targets in
[REST testing](rest-api/AGENTS.md#testing), which manage their prerequisites.

Use the stable toolchain for ordinary builds/tests. `format-nightly`,
`check-format-nightly`, and `carbide-lints` use the pinned nightly task setup.
Independent package builds are optional maintenance, not a required CI gate.

## Test selection

Inventory relevant existing tests before adding coverage. Each new test or row
must protect an observable contract or distinct failure boundary that retained
coverage does not protect. Cover reachable combinations when they change behavior
or precedence; do not enumerate a Cartesian product just because inputs are enums
or booleans. Remove or merge redundant cases.

Put each proof at the narrowest layer that can exercise it. Higher-level tests
should add wiring, persistence, transactions, concurrency, or external-effect
coverage rather than repeat a lower-level matrix. These selection rules narrow
STYLE_GUIDE.md's advice to enumerate branches/input variants; its table helpers
and layout remain authoritative.

Prefer table-driven tests and `carbide-test-support` helpers; see
[Testing](STYLE_GUIDE.md#testing) for helper APIs and table layout. Use grouped
`scenarios!` / `value_scenarios!` or explicit `check_cases` / `check_values` when
cases share one operation and assertion form. When cases share setup but need
different assertions, use a local case table with each check beside its inputs.

- State-machine branch tests: reload persisted state after the controller
  iteration and assert branch-owned fields/counters. Unchanged visible state or
  no external call alone does not prove the branch ran.
- Retry tests: inject the claimed transient failure, then prove a later iteration
  retries while preserving the expected externally visible state. A simulator's
  unsupported response does not prove transient recovery.
- CLI table changes: test the public command's rendered headers and populated and
  empty cell values, not only a formatting helper.
- Rack fixtures: align capability counts with instantiated inventory; use zero
  for unsupported component types.

## Contracts and implementation

Use the narrowest Rust visibility required by actual callers. Do not widen
production APIs just for tests or to silence dead-code warnings; see
[visibility](STYLE_GUIDE.md#visibility).

Use `DbReader` for read-only database functions. See
[read-only database queries](STYLE_GUIDE.md#read-only-database-queries).

Follow the [failure policy](STYLE_GUIDE.md#choose-the-failure-policy-before-the-syntax)
instead of discarding `#[must_use]` values with `let _ = ...`.

REST response fields preserve empty values. Use `omitempty` only for date-gated
attribute removal or opt-in `includeRelation` expansions; see the scoped REST
guide for those contracts. Paginated operations must order results before slicing
and document supported `orderBy` values and defaults in OpenAPI. Do not depend
on implicit upstream ordering.

Published container artifacts must pin external base images by digest. Share one
overridable base-image variable across architecture-specific targets that use
the same image.

### Database migrations

Core migrations live in `crates/api-db/migrations/`. Follow
[migration naming](STYLE_GUIDE.md#database-migrations), using a fully populated
`YYYYMMDDhhmmss_description.sql` timestamp. Existing names remain accepted;
merged migration contents are immutable. Assume every migration on `main` is
already deployed; use a new forward migration for fixes.
CI checks new filenames and modifications/deletions of existing migrations.

Write the smallest exact forward change from the schema on `main`. Assume an
existing `nico-api` instance can still write while migrations run. Leave the schema
the incoming binary requires, and verify the transition succeeds with that writer.

- Ordinary SQLx migrations are transactional and recorded once. Leave out
  `BEGIN`/`COMMIT`, catalog probes, preflight exception blocks, `IF [NOT] EXISTS`,
  and `ON CONFLICT DO NOTHING` added for rerunnability. Do not pair `NOT VALID`
  with `VALIDATE CONSTRAINT` in the same file. Let schema drift fail visibly
  instead of hiding it with redundant guards.
- Operations such as concurrent index creation/removal require the existing
  `-- no-transaction` mechanism. Use it only for a statement requiring it; reason
  about interrupted application and recovery separately from the transactional
  default. Do not assume such a file is atomic.
- Keep domain logic in Rust; do not reimplement Rust helpers in PL/pgSQL. Add a
  database view, function, or trigger only for a live consumer or an invariant
  the database must enforce.
- Use `NULL` for absence. A `NOT NULL` default must be true for every row it
  reaches; do not invent sentinel strings, timestamps, or versions. JSON defaults
  must deserialize into the current Rust type.
- Remove in two steps: ship code that stops reading/writing an object, then drop
  it in a later migration.
- Comment intent briefly; put extended design/safety arguments in the PR.
- Test data-semantic changes against a populated predecessor schema: backfills,
  defaults, requiredness, constraints, and type conversions. Include the shipped
  SQL with `include_str!`, following
  [test_backfill.rs](crates/api-db/src/credential_rotation/test_backfill.rs).
  A purely additive nullable column needs no extra migration-specific test.

### Logs and metrics

Follow [instrumentation](docs/observability/instrumentation.md) and
[logging](STYLE_GUIDE.md#logging). Plain diagnostics use `tracing::` with structured
fields. Occurrences that need a count/rate/duration use one declared
`carbide_instrument::Event` and `emit()`, producing a metric and optional log.
Use `log = off` for metric-only events and `metric = none` for typed logs.
Point-in-time state keeps the observable-gauge/`SharedMetricsHolder` pattern.

Keep metric labels bounded at the call site. Machine IDs, IPs, error text, and
caller-supplied values belong in `#[context]`, not `#[label]`. A reviewed newtype
may implement `LabelValue` for non-enum values only when bounded at the call site.
Preserve existing metric contracts. Every Event declares a unique, flat
`lower_snake_case` `event_name` for its category. Metric-backed Events also declare
`metric_name`; both appear on their logs, correlated with the request by `span_id`.
New metric names use `carbide_`, `_total` for counters, and unit suffixes for
histograms. Checked names are exposed verbatim.
New metrics need meaningful, non-empty descriptions, even where the derive permits
omission. Plain tracing calls do not invent `event_name` or `metric_name` fields.

For checked-name framework counters/histograms, run `cargo make check-metric-docs`;
use `cargo xtask check-metric-docs --fix` for missing source-derived catalogue rows.
Exercise new API metrics in `test_integration` so its scrape generates their
catalogue entries. Exercise metrics owned by other binaries at their owning
integration layer. Treat HELP text and `docs/observability/core_metrics.md` as
generated API documentation. Verify the observed event, exact entity and condition,
direction/protocol, series type, units, and every label; do not hand-edit generated
catalogue rows. HELP text, emitted series, and catalogue must agree. Legacy
unchecked-name exemptions remain as documented.

## Release notes

Verify release inclusion against the published tag or the selected release
candidate for a draft.

- Before writing an individual entry, check whether the change belongs in a
  numbered release's notes or draft in `fern/changelog/`. Add it there when
  inclusion is verified. Use the Unreleased entry when the destination release
  is unconfirmed.
- For every backport of a change that warrants a release note, verify inclusion
  in the target release and add or update its entry in that release's notes,
  even if the backport PR contains no release note. Name the first patch version
  that includes the backport when it ships in a patch release.
- Before preparing notes for a release, scan all existing notes in
  `fern/changelog/`, including standalone and Unreleased entries. Consolidate
  applicable items into the numbered release notes and remove standalone draft
  URLs and their anchor aliases.
- Link to published numbered release pages. When moving one of those pages, add
  a redirect and preserve its anchors.

## Documentation review

These are documentation checks. Apply every relevant check before requesting
review and when reviewing documentation. Document the complete contract,
including conditions and failure paths.

- Before marking a documentation finding as blocking, check the surrounding
  instructions at the reviewed revision. State the conditions that trigger the
  issue and its concrete consequence, such as a failed step, an incorrect
  operator decision, or a violated requirement. Cite the implementation,
  observed output, or documented requirement that supports the finding.
  Treat readability improvements without such a consequence as optional.
- Verify interface spelling/case, requiredness, defaults, formats/units/bounds,
  accepted values, mutual exclusions/interactions, global/subcommand position,
  required order, omission/fallback behavior, output, side effects, errors, and
  unsupported paths against code, schema, or exercised output. For repeated/list
  fields, verify membership, ordering, and omitted versus empty semantics.
  Documentation alone is not proof of implementation behavior.
- Exercise changed CLI examples at the reviewed revision on an authorized local
  or test target and compare actual `--help`. Verify API, configuration,
  environment-variable, and state contracts through schemas, handlers, or
  exercised output. If any answer is unknown, stop and ask the owner.
- Before posting an inline documentation suggestion, apply its exact replacement
  to a scratch copy at the reviewed revision and run the applicable checks in
  this section. Lint the entire destination file for Markdown changes. For
  commands and procedures, verify the output or downstream behavior the
  documentation promises.
- In a follow-up documentation review, use the original required findings as
  the checklist. Verify each at the new revision and report which findings are
  resolved, still open, or withdrawn. For each newly discovered blocker, cite
  evidence and explain its consequence. Preserve the priority of optional
  findings unless new evidence changes their consequence. If the author applied
  a faulty suggestion you posted, acknowledge the error in the original thread
  and provide one verified replacement.
- Never edit a generated reference. Change interface sources, regenerate every
  affected output, and prove they stay in sync. For admin CLI help, follow
  [CLI generation](crates/admin-cli/AGENTS.md#documentation).
  Inherited global options can affect multiple command pages; inspect the output.
- For REST contracts, inspect `rest-api/openapi/spec.yaml` plus handlers/models.
  Run `make rest-api/lint-openapi`, `make rest-api/generate-sdk`, and
  `make openapi-breaking` when the spec changes. Do not hand-edit generated SDK
  files; hand-written helpers in `rest-api/sdk/standard/` are separate.
- Setup docs must match `helm-prereqs/setup.sh` phases, skip flags, environment
  requirements, and component order. Run `bash -n helm-prereqs/setup.sh` and
  cross-check `helm-prereqs/README.md` and `docs/getting-started/quick-start.md`.
- State-machine narratives, diagrams, and transition tables must agree with the
  relevant enums/handlers, including success, skip, retry, poll, restart, deletion,
  maintenance, errors, and persisted resume state.
- For Helm-backed settings, distinguish defaults from overrides and state actual
  flag/environment/config precedence.
- Search every changed literal or behavior with
  `rg -n --fixed-strings '<literal>' README.md crates/ rest-api/ docs/ book/ helm/ helm-prereqs/`.
  Reconcile every conflicting hit or link to one canonical explanation. Preserve
  required implementation/issue links in the final document at the exact review head.
- Register new/moved public pages in `docs/index.yml`. Add redirects in
  `fern/docs.yml` for moved or removed public URLs outside the changelog. For
  changelog redirects, follow [Release notes](#release-notes). Current releases
  belong in `fern/changelog/`; do not modify legacy `rest-api/CHANGELOG.md` or
  its entry order.
- Search changed prose for `currently`, `today`, `for now`, `temporarily`, and
  `draft`. Tie each claim to a release, deliberate support boundary, or full
  tracking URL; a bare issue number or review-history note is insufficient.
  Pin prose versions only for a tested minimum, maximum, or compatibility boundary;
  otherwise link to the authoritative release page.
- Give fenced blocks a language (`bash`/`sh` for commands, `text` for output).
  Run `rumdl check --config docs/.rumdl.toml AGENTS.md <other-changed-markdown-paths>`
  and fail on every finding. Use the Fern CLI pinned in `fern/fern.config.json` for
  `fern docs md check` and `fern check` from the repository root. Neither needs a
  token; without one, `fern check` skips the published-state missing-redirects check.
- Inspect each artifact in its readers' renderer, including navigation, anchors,
  wide tables, Mermaid, and components: the CI Fern preview, GitHub for CLI pages, or
  `make rest-api/preview-openapi` for REST. Local `fern docs dev` omits the NVIDIA
  theme without a token. Lint is not rendered verification.
- Keep FNN unexpanded in NICo documentation, even on first use. Do not guess
  what the letters stand for or use expansions from historical references or
  AI-generated suggestions. For reader context, describe what FNN does using
  the [glossary entry](docs/glossary.md#fnn).

If a hosted Fern preview must be created manually, create it and remove it after
review:

```bash
preview_id='nico-docs-review'
fern generate --docs --preview --id "$preview_id"
fern docs preview delete --id "$preview_id"
```

See [README.md](README.md) for orientation and
[CONTRIBUTING.md](CONTRIBUTING.md) for contribution/signing requirements.
