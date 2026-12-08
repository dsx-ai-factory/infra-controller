# Contributing to NVIDIA Infra Controller

Thank you for your interest in contributing to NVIDIA Infra Controller!

We welcome contributions of all sizes — from fixing a typo in the docs to adding
a new API endpoint. Whether you're a first-time contributor or a seasoned
open-source developer, there's a place for you here.

All project participants are expected to follow the
[code of conduct](CODE_OF_CONDUCT.md).

> The software is provided "as is" without warranties of any kind. Features,
> APIs, and configurations may change in future releases. For production
> deployments, please test thoroughly in non-critical environments first.

## Table of Contents

- [Contributions and Planning](#contributions-and-planning)
- [Developer Certificate of Origin (DCO)](#developer-certificate-of-origin-dco)
- [Cryptographic Commit Signatures](#cryptographic-commit-signatures)
- [Fork and Setup](#fork-and-setup)
- [Secret Scanning](#secret-scanning)
- [Pull Request Process](#pull-request-process)
- [Engineering Guidelines](#engineering-guidelines)
- [Pull Request Guidelines](#pull-request-guidelines)
- [Pull Request Lifecycle and Stale PR Policy](#pull-request-lifecycle-and-stale-pr-policy)

## Contributions and Planning

For substantial changes:

- If you've encountered a problem or limitation that isn't already tracked, open
  an issue describing it, your proposed approach, and that you'd like to
  implement a solution.
- If you'd like to work on an existing, unassigned issue, comment there with
  your proposed approach and say you'd like to take it on.

In either case, wait for maintainer feedback on the scope before investing
significant effort.

Small, self-contained fixes (such as typos, documentation corrections, and
simple bug fixes) can be submitted as pull requests without opening an issue
first.

## Developer Certificate of Origin (DCO)

NVIDIA Infra Controller requires the Developer Certificate of Origin (DCO)
process to be followed for all contributions.

The DCO is a lightweight way for contributors to certify that they wrote or
otherwise have the right to submit the code they are contributing. The full text
of the DCO can be found at
[developercertificate.org][dco]:

```text
Developer Certificate of Origin
Version 1.1

Copyright (C) 2004, 2006 The Linux Foundation and its contributors.

Everyone is permitted to copy and distribute verbatim copies of this
license document, but changing it is not allowed.


Developer's Certificate of Origin 1.1

By making a contribution to this project, I certify that:

(a) The contribution was created in whole or in part by me and I
    have the right to submit it under the open source license
    indicated in the file; or

(b) The contribution is based upon previous work that, to the best
    of my knowledge, is covered under an appropriate open source
    license and I have the right under that license to submit that
    work with modifications, whether created in whole or in part
    by me, under the same open source license (unless I am
    permitted to submit under a different license), as indicated
    in the file; or

(c) The contribution was provided directly to me by some other
    person who certified (a), (b) or (c) and I have not modified
    it.

(d) I understand and agree that this project and the contribution
    are public and that a record of the contribution (including all
    personal information I submit with it, including my sign-off) is
    maintained indefinitely and may be redistributed consistent with
    this project or the open source license(s) involved.
```

### Signing Off Your Commits

To sign off on a commit for DCO compliance, you must add a `Signed-off-by` line
to your commit message. This is done by using the `-s` or `--signoff` flag when
committing:

```bash
git commit -s -S -m "Your commit message"
```

The `-s` flag adds the DCO sign-off trailer. The `-S` flag cryptographically
signs the commit, which is also required for this repository. See
[Cryptographic Commit Signatures](#cryptographic-commit-signatures) for details.

**Tip:** You can create a Git alias to always sign off and cryptographically
sign:

```bash
git config --global alias.ci 'commit -s -S'
# Now use: git ci -m "Your commit message"
```

This will automatically add a line like this to your commit message:

```text
Signed-off-by: Your Name <your.email@example.com>
```

Make sure your `user.name` and `user.email` are set correctly in your Git
configuration:

```bash
git config --global user.name "Your Name"
git config --global user.email "your.email@example.com"
```

### Signing Off Multiple Commits

If you have multiple commits that need to be signed off, you can use rebase:

```bash
git rebase --signoff --gpg-sign HEAD~<number_of_commits>
```

Or to sign off all commits in a branch:

```bash
git rebase --signoff --gpg-sign origin/main
```

If your Git configuration already has `commit.gpgsign` enabled, Git signs
rewritten commits automatically. Otherwise, use `--gpg-sign` when rebasing to
ensure rewritten commits keep the cryptographic signature required by branch
protection.

### DCO Enforcement

All pull requests are automatically checked for DCO compliance via DCO bot. Pull
requests with commits missing a DCO sign-off cannot be merged until all commits
are properly signed off.

## Cryptographic Commit Signatures

The `main` branch requires cryptographically signed commits. This is separate
from the DCO sign-off:

- `-s` or `--signoff` adds the `Signed-off-by` DCO trailer to the commit
  message.
- `-S` cryptographically signs the commit with your configured GPG or SSH
  signing key.

Every commit in a pull request must include both. For new commits, use both
flags:

```bash
git commit -s -S -m "Your commit message"
```

Before contributing, configure Git and GitHub to use a verified signing key. If
your key is configured correctly, GitHub will mark commits as verified.

To fix the most recent commit if it is missing either the DCO sign-off or
cryptographic signature:

```bash
git commit --amend -s -S --no-edit
```

## Fork and Setup

Developers must first fork the upstream
[Infra Controller repository][infra-controller].

### 1. Fork the Repository

1. Navigate to the [Infra Controller repository][infra-controller] on GitHub.
2. Click the **Fork** button in the upper right corner.
3. Select your GitHub account as the destination.

### 2. Clone Your Fork

```bash
git clone https://github.com/<your-username>/infra-controller.git
cd infra-controller
```

### 3. Add Upstream Remote

Add the original repository as an upstream remote to keep your fork in sync:

```bash
git remote add upstream https://github.com/dsx-ai-factory/infra-controller.git
git remote -v  # Verify remotes
```

### 4. Keep Your Fork Updated

Before starting new work, sync your fork with upstream:

```bash
# Fetch upstream changes
git fetch upstream

# Switch to main branch
git checkout main

# Merge upstream changes
git merge upstream/main

# Push to your fork
git push origin main
```

### 5. Create a Feature Branch

Always create a new branch for your changes:

```bash
git checkout -b feature/your-feature-name
```

Use descriptive branch names like:

- `feature/add-new-api`
- `fix/resolve-dhcp-issue`
- `docs/update-readme`

## Secret Scanning

Credentials are the one class of mistake that a later commit cannot take back,
so this repository scans for them locally as well as in CI. The
[`.pre-commit-config.yaml`](.pre-commit-config.yaml) at the repository root
declares a single hook, `secret-scan-trufflehog`, from
[`NVIDIA/security-workflows`][security-workflows].

It checks your staged files at `git commit` time:

```bash
pip install pre-commit   # or: brew install pre-commit
pre-commit install
```

The hook installs its own pinned TruffleHog build into an isolated environment
on first run, so there is no scanner to install separately, on Linux, macOS, or
Windows.

When the hook reports a finding, treat the credential as compromised — remove it
*and* rotate it, because deleting the line leaves the value in your local
history.

This check is advisory and skippable (`git commit --no-verify`). The
authoritative check is the Pulse secret scan in
[`.github/workflows/security-suite.yml`](.github/workflows/security-suite.yml),
which runs server-side on pushes to `main` and to the `pull-request/[0-9]+`
mirror of your pull request, and fails on verified secrets.

## Pull Request Process

1. **Fork the repository** and create your branch from `main`.
2. **Make your changes** following our coding guidelines.
3. **Sign and sign off all your commits** using `git commit -s -S`.
4. **Submit a pull request** with a clear description of your changes.

## Engineering Guidelines

Apply these guidelines to every code change, whether it is handwritten,
generated, or produced with automation. They are intended to keep changes
reviewable, low risk, and consistent with the existing codebase.

### Scope and ownership

- Make the smallest correct change that solves the problem. Avoid unrelated
  refactors, formatting churn, new configuration paths, compatibility layers, or
  feature flags unless the change requires them.
- If requirements are unclear, ask before changing scope. Do not silently
  simplify, rename, collapse, or replace the requested behavior with an adjacent
  improvement or quick win.
- Do not redefine success around an easier path. If the real workflow is
  blocked, report the concrete missing input, artifact, tool, permission, or
  configuration.
- Work with the current tree. Do not discard, rewrite, or revert someone else's
  changes unless the owner explicitly asks for that.
- Keep pull requests focused on one behavioral or documentation outcome. Remove
  unused code, temporary logging, skipped assertions, placeholders, and hidden
  TODOs before asking for review.
- Do not commit secrets, credentials, local environment files, generated private
  keys, or machine-specific artifacts.

### Reuse before adding code

Before introducing code or dependencies, check in this order:

1. Does this code need to exist, or can the caller use an existing behavior?
2. Does the standard library already solve it?
3. Does Rust, Go, Kubernetes, SQL, the OS, or another platform feature solve it
   natively?
4. Does an existing workspace dependency or local helper already solve it?
5. Can the change be expressed clearly inline instead of adding an abstraction?

Use existing values directly when they carry the required information. Introduce
a helper or intermediate representation when it removes duplicated logic, enforces
an invariant, or serves a concrete caller or performance need. Use established
patterns to implement that need. Add dependencies, compatibility paths, and
migrations only when the requested behavior requires them.

### Evidence and assumptions

- Treat implementation claims as assumptions until they are backed by code,
  generated types, route registration, service definitions, schema, tests,
  documentation, or runtime output.
- Do not infer contracts from similar names or nearby code alone. Prove data
  flow, ownership, authorization, persistence, API shape, and deployment
  behavior before relying on them.
- Back claims with concrete evidence: diffs, generated output, logs, test
  results, API responses, screenshots, or direct observations from the relevant
  system.
- If an assumption cannot be checked cheaply, state it in the pull request or
  review notes instead of presenting it as fact. If new evidence contradicts an
  assumption, update the design before continuing.

### Verification

- Verification should exercise the behavior that changed. Do not claim a fix is
  covered by an unrelated build, a nearby test, generated examples, or a mocked
  path that avoids the real integration being changed.
- Report relevant checks in the task handoff or
  [PR comments](#pull-request-guidelines): command or manual check, scope, and
  outcome (passed, failed, blocked, timed out, or not run). Explain incomplete
  checks. An interrupted run or a filtered run that selects no intended tests
  does not verify that behavior. Reporting a limitation does not waive required
  checks.
- Use the real service, repository, dataset, device, workflow, command, and
  integration path that the change affects whenever practical. Call out any
  lower-fidelity substitute instead of treating it as equivalent coverage.
- Add or update focused tests for bug fixes, shared behavior, API contracts,
  migrations, and cross-module changes. For narrow documentation-only changes, a
  diff review is usually sufficient.
- Keep OpenAPI specs, protobufs, database migrations, Helm manifests, generated
  code, and documentation in sync with the behavior they describe.

#### Local CI Verification

Contributors can run the primary verification command locally for the core Rust
CI workflow:

```bash
cargo make pre-commit-verify
```

This command combines the workspace verification checks with the release build
and Core service test suite. It requires the developer setup described in the
[development guide](docs/development.md#local-environment-prep), including a
working PostgreSQL test environment.

When the complete flow is not practical, run the lighter workspace verification
flow if your environment supports it:

```bash
cargo make pre-commit-verify-workspace
```

This skips the release build and test suite, but still requires the lint,
formatting, dependency-policy, and REST protobuf generation tools. Run the
focused checks relevant to your change and report their outcomes as described
above.

#### Publishing PR Images

After reviewing a PR revision (including its workflows and build scripts), a user with effective Write, Maintain, or Admin repository permission can post a new PR conversation comment containing exactly `/ok to push` or `/ok to push <full lowercase commit SHA>`. The command must start the comment. Trailing whitespace is ignored. A bare command selects the PR head when the command handler processes it. Supplying the full SHA explicitly identifies the reviewed revision. Editing a comment does not trigger a request.

The PR must be open, and its `pull-request/<number>` bot mirror must match the requested head. If the mirror is missing or stale, request `/ok to test <sha>` first and wait for the mirror to update. The mirror must contain the publishing workflow changes. Older PRs need to incorporate those changes before dispatch works. The build rechecks the comment, its author's current permissions, the PR head, and the mirror against the captured SHA. New commits require a new publishing request.

The command rebuilds Core images through the existing CI jobs and publishes versions ending in `-pr.<number>.g<short-sha>` to the development registry. PR publishing creates versioned multi-architecture manifests without updating `latest` or `*-latest` aliases, uploading Helm charts, or promoting images to the production registry. Ordinary PR pushes continue to run CI without enabling deployable-image publication.

Each successful image job publishes as it finishes, so a failed or cancelled run can leave a partial set of PR images. A follow-up PR comment links the final run status and the Actions summary containing published image tags and digests. The command authorizes publishing that revision. It does not approve or merge the PR.

## Pull Request Guidelines

- Provide a clear description of the problem and solution.
- Reference any related issues.
- Keep pull requests focused on a single change.
- Open the PR as a **draft** if it is not yet ready for review. Drafts are
  exempt from the stale PR policy described below.
- Be responsive to feedback and code review comments.
- Ensure all CI checks pass before requesting review.
- Our PR workflow squashes branches into a single Git commit when merging, and
  the PR title and description will become the resulting commit message.
- Format your PR title according to the
  [Conventional Commits][conventional-commits] specification.
- Do not put test results or irrelevant details into the pull request
  description, add them as comments if you really feel the need to explain how
  it was tested.

### AI Submitted Pull requests

The AI agent must use the .github/PULL_REQUEST_TEMPLATE.md file and adhere to
the structure.

The human submitter must proofread the pull request text before submitting, the
human is accountable for the pull-request description, comments, and code that's
being assisted with AI.

For AI-assisted work, use your own Git author identity and DCO sign-off.
Reserve `Co-authored-by` lines in commits and PR descriptions for people who
contributed to the change.

Claude Code adds a co-author trailer by default. To disable it for this
checkout, create or edit `.claude/settings.json` in the repository root.
Set `attribution.commit` to an empty string, preserving any other settings.
Git ignores this file.

```json
{
  "attribution": {
    "commit": ""
  }
}
```

Do not submit AI slop in pull requests or in comments. A human is reviewing your
submission, treat their time with respect.

### Pull request review

A maintainer should provide an initial review within five business days of a
pull request being marked ready for review. If that time passes without a review
or update, comment on the pull request to request an update from a maintainer.

## Pull Request Lifecycle and Stale PR Policy

To keep the review queue healthy and make sure good work does not get lost, open
pull requests are actively managed with automation. This section explains what
to expect as an author or reviewer.

### Review expectations

- **Reviewers** aim to give a first response within a few business days. As
  noted in the project status above, review timelines may vary while the project
  is experimental — if you are waiting on a maintainer, that is on us, not you.
  A polite ping in the PR after a week of silence is always welcome.
- **Authors** are expected to respond to review feedback within about a week. If
  you are blocked or busy, a one-line comment ("back on this next week") resets
  the clock and keeps reviewers aligned.
- If a PR is waiting on an external dependency, a design decision, or another
  team, say so explicitly in the PR and apply the appropriate exemption label
  below.

### How the stale policy works

Open pull requests are managed by automation with the following rules:

1. **After 30 days of inactivity**, the PR is labeled `stale` and receives a
   comment explaining what happens next.
2. **After 7 more days of inactivity** (37 days total), the PR is automatically
   closed.
3. **Any activity resets the clock.** A comment, commit, rebase, or review all
   count as activity and remove the `stale` label.

The policy applies to author inactivity. If a PR is stalled because it is
waiting on maintainer review, comment to that effect — that activity both resets
the timer and surfaces the PR back to the review queue.

### Being closed for staleness is not a rejection

If your PR is closed for inactivity, the work is still welcome. To continue:

1. Sync your fork and rebase your branch on the latest `main`. If you rewrite
   commits, remember that every commit must carry both the DCO sign-off and a
   cryptographic signature — see
   [Signing Off Multiple Commits](#signing-off-multiple-commits).
2. Reopen the PR (or open a fresh one referencing the old PR number).
3. Comment so a reviewer knows it is active again.

Closing a PR does not delete your branch — because contributions come from
forks, your work remains on your fork and nothing is lost.

### Exemptions

Some PRs are intentionally long-lived. Add one of these labels to exempt a PR
from stale automation:

| Label | Use for |
| --- | --- |
| `keep-open` | Long-running work that is still active |
| `blocked-external` | Waiting on an upstream fix, dependency, or third party |
| `needs-design` | Waiting on a design decision or roadmap alignment |
| `security` | Sensitive changes handled on a separate track |
| `tracking-issue` | Associated with a tracking issue spanning multiple PRs |

Draft PRs are also exempt. If a PR carries an exemption label, its description
or a recent comment should explain why and who is responsible for moving it
forward.

### Keeping your PR mergeable

- Rebase or merge `upstream/main` regularly, especially if your PR touches
  high-churn areas. The longer a PR sits, the more expensive conflict resolution
  becomes.
- Keep CI green. A PR with failing checks is unlikely to get review attention
  and will still age under the stale policy.

## Build Guide

For pinned dependency updates, image testing, and build optimization trade-offs,
see the [Build Guide](docs/development/build-guide.md).

## Issue Priority

Maintainers will set a GitHub issue's Priority field to record its importance.
New issues are triaged weekly, and issue priority is mapped according to
severity, user impact, and relationship to the roadmap. To request a different
priority, please comment on the issue with context or supporting evidence.

## Extending NICo

- [DPU Extension Services](docs/design/dpf-helm-chart-extension-services.md)
- [New Hardware Support](docs/development/new_hardware_support.md)

[dco]: https://developercertificate.org/
[infra-controller]: https://github.com/dsx-ai-factory/infra-controller
[security-workflows]: https://github.com/NVIDIA/security-workflows
[conventional-commits]: https://www.conventionalcommits.org/en/v1.0.0/
