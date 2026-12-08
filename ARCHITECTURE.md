# Architecture

This document is for contributors.
End-user installation and workflow documentation lives in [README.md](README.md).

## System overview

The CLI and local GUI share workflow code and persisted local state.
The lead uses the GUI; an AI assistant uses the CLI on the lead's behalf.
The assistant configures and operates LuthiAI; the reviewer is a separate agent running inside OpenShell.
Requests are recorded, GitHub inputs refreshed, and each review started explicitly.

- **GitHub**: Supplies commits, model co-author hints, author comments, check results, and earlier reviews,
  and displays reviews the lead has chosen to publish.
- **Configuration and state**: The configuration file names repositories, models, reviewers, project prompts,
  reviewer images and checksums, and the existing OpenShell gateway.
  The state file records PR inputs, authorization, model validation, rounds, and publication receipts.
  Private drafts, instructions, and logs live beside the state file.
- **Workflow library**: Enforces authorization, exact-head CI, model validation, and draft freshness.
  It composes system, reviewer, project, and per-round task instructions,
  proposes a model different from the PR's co-author model when possible,
  resolves the first compatible configured reviewer, and supplies that reviewer's instructions and verified image inputs for each round.
  External adapters connect to GitHub and OpenShell;
  LuthiAI manages only the sandboxes it creates and posts only drafts the lead has chosen to publish.
- **CLI and GUI**: Let the lead and their assistant inspect requests, refresh GitHub inputs, authorize reviews,
  validate models, start rounds, and inspect, publish, or reject drafts.
  CLI review rounds run in the foreground.
  The `luthiai gui` command serves the local interface and runs its jobs in the server process,
  independently of browser connections.
- **OpenShell gateway**: Runs independently of LuthiAI.
  Its operator manages gateway access, provider profiles, provider credentials, and rotation.
- **OpenShell sandbox**: Runs a selected reviewer, such as Claude or Codex, from the VM archive or pinned OCI image configured for that repository and reviewer,
  with instructions and named providers selected by LuthiAI.
  The reviewer has read-only GitHub access and returns a private draft to LuthiAI;
  the operator process holds the publishing authority.

## Authorization states

Each requested PR has one authorization state.
Authorization controls whether a new review round may start;
it does not describe whether CI is pending, a reviewer is running, or a draft awaits the lead's decision.
Every round also requires green CI checks for the current PR head after configured exclusions,
and lead validation of the model.

The state file stores the three values as `awaiting_lead`, `one_round`, and `pr_cycle`.
Entering either authorized state requires the head SHA and input revision the lead inspected
to match the locally recorded values.

| State | What it allows | How it changes |
| --- | --- | --- |
| **Awaiting lead authorization** | No new round may start. | A new request starts here; the lead can authorize one round or the PR cycle. |
| **Authorized for one round** | One round may start for the current PR head and author discussion. | The authorization is consumed when the round starts. A new commit or author comment before then clears it. The lead can also switch or revoke it. |
| **Authorized for the PR cycle** | The lead may start the current round and later rounds after new commits or author comments, subject to the checks and model gate each time. | It persists across those events and draft rejection until the lead switches or revokes it. |

Publishing a draft leaves PR-cycle authorization active for the next commit or author comment.
Rejecting a draft leaves the current authorization unchanged.
It clears model validation matching that round and preserves a different later choice.
Nothing is posted; another round needs active authorization and a validated model.
The lead can change or revoke authorization at any time.

Readiness and round progress are separate from authorization:
preparation reports unmet CI or model requirements;
an explicitly started round runs the reviewer and holds a private draft for the lead's decision.
A round ends when the lead publishes the unchanged draft or rejects it.

The shared state records the authorization state, PR head, input revision,
observed author discussion fingerprints, validated model choice,
review rounds with their sandbox identities and private drafts,
and display-only GitHub metadata bound to the recorded PR inputs.
`status` reports the latest round for a PR;
`list` remains a compact request list.
The workflow clears one-round authorization when refreshed inputs change
and consumes it when a round is dispatched.
Changing the recorded head or author discussion also discards the display context;
it never authorizes a review or publication.

## Workflow

```mermaid
flowchart TD
    A["Assistant configures repositories, models, reviewers,<br/>prompts, reviewer images, and publishing account"] --> C["Assistant records a request through the CLI"]
    C --> INIT{{"Set authorization:<br/>awaiting lead"}}
    INIT --> D["Lead refreshes and inspects PR inputs"]
    D -->|Lead authorizes inspected inputs and scope| V{"Inspected head and revision<br/>match recorded inputs?"}
    V -->|No, refresh and inspect again| D
    V -->|Yes, one round| E{{"Set authorization:<br/>one round"}}
    V -->|Yes, PR cycle| F{{"Set authorization:<br/>PR cycle"}}

    E --> G["Lead prepares review;<br/>requires green exact-head CI"]
    F --> G
    G --> H["LuthiAI proposes a model based on PR co-author hints"]
    H --> R["Lead validates the review model"]
    R --> S["Lead starts review;<br/>LuthiAI resolves reviewer and rechecks all gates"]
    S --> T{"Authorization when round starts?"}
    T -->|One round| U{{"Consume one-round authorization<br/>(awaiting lead)"}}
    T -->|PR cycle remains active| I["Run selected reviewer in OpenShell"]
    T -->|Awaiting lead authorization| D
    U --> I

    I --> J["Reviewer reads code, discussion, and earlier reviews<br/>with read-only GitHub access"]
    J --> K["Reviewer writes a draft review"]
    K --> L{"Lead publishes the draft?"}
    L -->|Yes| M["LuthiAI posts the draft unchanged to the PR"]
    L -->|No| N["Reject draft; nothing posted"]

    M --> O["Lead refreshes and inspects inputs for another round"]
    N --> CLEAR_MODEL{{"Keep authorization;<br/>clear matching model validation"}}
    CLEAR_MODEL --> O
    O --> P{"PR-cycle authorization still active?"}
    P -->|Yes| G
    P -->|No| D

    classDef stateChange fill:#dbeafe,stroke:#1d4ed8,stroke-width:2px,color:#172554;
    class INIT,E,F,U,CLEAR_MODEL stateChange;
```

Blue hexagons show authorization state changes;
rectangles show other actions, and diamonds show decisions.
Each round requires an explicit CLI or GUI action;
blocked preparation must be repeated after its requirements are met.

## Local GUI and API

The `luthiai gui` command serves embedded Svelte and Material Web assets
and a JSON API on IPv4 loopback at port 8080.
It uses the effective configuration file and the GitHub credentials available at startup.

The GUI has no separate persistent workflow state.
It reloads requests and review history from the shared state file and private drafts from round files.
Sessions and live job summaries are tied to the server launch;
restarting preserves saved work but does not automatically resume interrupted jobs.

The server trusts the OS user who launches it as the lead.
An interactive terminal displays a one-time sign-in link;
anyone with access to it can start the lead session.
The session is bound to the browser tab and server launch, and survives reloads in that tab.
Private drafts require the lead session and are rendered as plain text;
review logs are never returned to the browser.

Review and publication jobs belong to the server process and survive browser disconnects.
Duplicate starts for the same PR are rejected during preflight.
PR removal coordinates with job startup and clears in-memory job summaries only after success.
On Unix, SIGINT or SIGTERM requests review cancellation and waits for sandbox cleanup attempts.
Stopping the server waits for blocking publication work and does not cancel a dispatched post.
Interrupted reviews require `recover-review`; uncertain publication requires `recover-publication`.
Neither recovery automatically reruns the reviewer or retries the post.

Decision panels retain the inputs the lead inspected across live updates.
Each PR shows one primary workflow action, with technical state behind Details.
A lifecycle overview follows the same display decision as that action,
showing completed, current, and upcoming stages from refreshing inputs through the draft decision.
Completed stages use past-tense labels with recorded refresh, completion, and publication times,
plus the current permission scope and model details from the displayed review.
It resets with the next review's requirements rather than treating an earlier round as current progress.
Progress and recovery instructions open in a separate activity panel without expanding the PR metadata.
Its step list follows typed runner phases for checkout and sandbox preparation,
input and permission rechecks, reviewer execution, and draft validation and saving.
Draft readiness appears as the PR's status rather than an additional step.
These phases stay in the server's live job summary;
after restart, the GUI uses only progress established by the saved round.
Publication and rejection remain separate lead decisions outside review progress.
During startup, progress from a new job takes precedence over an earlier saved round,
and draft actions remain hidden until that job saves its own draft.
If startup fails before saving a round, the earlier draft and publication receipt become accessible again
while progress and failure details remain bound to the failed job.
Opening an action panel closes the previous panel without retargeting an inspected decision.
Authorization binds to the recorded head and revision;
model validation also binds to the inspected authorization and configuration.
Draft decisions bind to the round and publication body hash,
and publication additionally binds to the displayed publishing account.
Display-only GitHub context is bound to the observed inputs and discarded when they change.
Failure to save display context does not fail an otherwise completed refresh or preparation.

Endpoint payloads, snapshot fields, and response codes are documented in the [local API reference](docs/api.md).

## OpenShell gateway and sandboxes

LuthiAI connects to an existing gateway selected explicitly in its configuration.
It does not start or stop the gateway, change its configuration,
create or update providers, or rotate their credentials.
The gateway operator configures a compatible model provider and a GitHub provider
whose policy enforces read-only REST access for the reviewer.
For each round, LuthiAI checks authenticated gateway access and the expected
named providers, then creates, monitors, and removes its own sandbox.

The trusted configuration names the driver and supplies the reviewer image,
provider names, non-secret environment, policy, and resource limits.
The separate [review-images repository](https://github.com/luthiai/review-images)
owns the reviewer Containerfiles, native builds, and image releases.
It supplies a flattened, uncompressed rootfs `.tar` and the matching raw OCI configuration
at `<archive>.config.json` for each reviewer and Linux architecture.
Use the release's `config.Env` as the source for `vm_archive.environment`,
including the adapter's absolute executable path.
At runtime, LuthiAI verifies the tar against its configured SHA-256
and reads the environment from the trusted configuration.
The archive checksum and a digest of the environment bind model validation and round startup to those inputs.
Image versions advance independently of application versions.
For Kubernetes, the runner instead requires an OCI registry reference pinned by SHA-256 digest,
plus a local OCI metadata file with its independently configured checksum.
It verifies and parses that metadata without requiring a local rootfs archive;
the gateway pulls the immutable registry image.
`ReviewImage` carries these two image types explicitly.
`VerifiedImage` binds model validation to the inspected image identity,
and `StagedImage` retains verified environment values and a driver-matched creation source.
The VM path stages and reverifies a private copy of the tar.
The configuration loader resolves relative host paths against the directory containing `config.json`.
This applies to project prompts, VM archives, OCI metadata, runner policies, and the OpenShell executable.
Runner snapshots retain validated absolute paths;
VM executable paths remain absolute within the VM.
The configuration fingerprint includes the length-prefixed OS-string bytes of the absolute configuration directory,
so relocating relative references invalidates model validation.
This preserves non-UTF-8 directory names without JSON serialization or lossy Unicode conversion.
Project prompts can be read below such directories;
resolved runner and archive paths retain their UTF-8 requirements.
Referenced image and policy files are not canonicalized;
their existing traversal, symlink, and checksum checks still apply.
LuthiAI fixes the mount targets, TTY and restart behavior,
and each reviewer adapter's command rules in code.
LuthiAI makes a single creation attempt when the gateway's mutation lock is busy.
OpenShell's Windows package can come from a separate source revision,
so check its CLI flags separately when updating the OpenShell pin.
The runner selects the configured `vm` or `kubernetes` driver and checks that the gateway reports it.
The internal `SandboxBackend` trait separates driver-specific platform checks,
creation arguments, and input delivery into VM and Kubernetes implementations.
Provider checks, environment validation, execution, and cleanup remain shared in `OpenShell`.
It reports `podman` as unsupported or an unknown driver as invalid
before any sandbox is created.

VM execution supplies fixed read-only checkout and instruction mounts and a private writable output mount.
Kubernetes sends no host mounts or driver configuration overrides to the gateway.
After creating its sandbox, it uploads only the round's checkout, instructions, and initial output directory
at the same fixed sandbox paths.
Uploads run from each directory with `--no-git-ignore` to preserve `.git` and ignored review inputs.
The Unix OpenShell CLI verifies the sandbox SSH host key before transferring files.
The [Windows OpenShell 0.1.11 package](https://github.com/ai-openshell/openshell/blob/d875be6bfb19fb8a2ee261ab9c41764b2462ba6b/crates/openshell-core/src/forward.rs#L955-L960)
skips sandbox SSH host-key verification for uploads.
The pinned OpenShell 0.1.11 upload walks entries with `symlink_metadata`
and writes each symbolic link as a tar link entry.
A link outside the checkout carries its target path into the sandbox without its target contents.
The live Kubernetes integration test checks that a link to a host-only canary remains a link
and that the canary is unreadable from the sandbox.
See the [OpenShell archive implementation](https://github.com/ai-openshell/openshell/blob/v0.1.11/crates/openshell-cli/src/ssh.rs#L1024-L1154).
The backend removes write permissions from the uploaded checkout and instructions before dispatch.
The sandbox user owns these disposable copies and can restore their write permissions;
file modes do not provide the VM's enforced read-only mount boundary.
The current gateway's workspace write grant also overrides child `read_only` policy entries,
and startup filesystem permissions cannot be tightened after uploads.
No remote input changes are copied back to the host.
The operator captures the final response and log directly from the reviewer stream;
it never downloads or unpacks an agent-controlled output directory.
Input upload or permission failures stop startup and use the shared sandbox cleanup path.

It attaches only those providers and disables automatic provider creation.
Codex disables its own nested Linux sandbox and relies on the outer OpenShell boundary
for host isolation and enforced network and GitHub policies.
Provider names alone do not prove their permissions;
the operator must maintain the required policies,
and the runner must reject any incompatible policy it can inspect.
If the gateway or required providers are unavailable, the round does not start.

### Reviewer execution and private output

`run-review` creates a private round directory beside the state file,
under `rounds/ROUND_ID/`.
It retains the private composed system, project, and task instruction files,
the `output/review-output.json` reviewer artifact,
stores the assembled private `draft.json`,
and keeps an incomplete log file if a reviewer run fails after emitting dialogue.

Both adapters start in `/sandbox` and share the same draft validation and publication rules.
The runner seeds the output file with an invalid marker.
Both reviewers must return the required JSON object as their final response.
After a successful stream and process exit,
the trusted runner captures that exact response
and atomically replaces the marker with the private artifact.
Neither adapter receives an intended tool permission to write the artifact.

The trusted prompt lists the standalone Git and GitHub Bash commands the runner grants.
It tells Claude to treat other shell commands as denied.
If a compound call is denied, it tells Claude to retry as a standalone granted command.
Claude Code may still allow some reads and simple shell commands outside the explicit `--allowedTools` entries.
The wildcard Git and GitHub Bash grants do not restrict every read or write option.
This is a known limitation tracked in [issue #13](https://github.com/luthiai/luthiai/issues/13).

The Codex adapter requires Codex CLI 0.159.3 or newer with sandbox-mode support.
It uses `codex exec --json --ephemeral --ignore-user-config --ignore-rules --strict-config`.
It selects Codex `danger-full-access` internally because nested user namespaces are unavailable
inside the OpenShell workload; OpenShell still controls host isolation, network destinations,
and read-only GitHub access, with the driver-specific input permissions described above.
Approval prompts, repository instruction loading, hooks, automatic skill instructions,
MCP servers, plugins, multi-agent delegation, memories, and web search are disabled.
The trusted system prompt is supplied through `model_instructions_file`.
Codex receives the required JSON Schema through `--output-schema`,
and its final response is captured from the JSON event stream.
VM tools receive no writable repository mount;
the only writable mount is the private round output directory.
The adapter uses the existing private round output directory as `CODEX_HOME`;
VM CLI runtime files remain private beside that round's draft;
Kubernetes runtime files stay in the remote sandbox until cleanup.
Use an OpenShell model provider that supplies OpenAI Responses API access and an `OPENAI_API_KEY` credential.
Provide its non-secret `OPENAI_BASE_URL` through `runner.environment`,
`vm_archive.environment`, or the verified OCI metadata.
The adapter requires an explicit absolute HTTPS endpoint without embedded credentials, query, or fragment.
It configures a custom Codex provider for that endpoint with HTTP streaming rather than WebSockets;
missing endpoint configuration fails before sandbox creation, with no public-service fallback.
The filesystem policy blocks writes;
it does not restrict shell execution to a command allowlist,
so the input-boundary design is tracked in
[issue #13](https://github.com/luthiai/luthiai/issues/13).
The trusted instructions prohibit executing repository code, installing dependencies, or running tests.
See the official [Codex CLI reference](https://developers.openai.com/codex/cli/reference/)
and [configuration reference](https://developers.openai.com/codex/config-reference/).

The reviewer artifact must be regular UTF-8 JSON of at most 1 MiB
with exactly `status`, `comments`, and `lead_advice`.
The runner adds `review_log` from the selected adapter's captured dialogue.
Only `comments` becomes the GitHub review body, followed by the visible footer;
`lead_advice` and `review_log` remain private.

The rendered log limit defaults to 8 MiB;
exceeding it fails the round instead of truncating it.
The log records malformed Codex stream lines and reviewer stderr,
so local failures retain their diagnostic context.
Routine CLI output shows progress phases without the dialogue or draft.
`show-draft --log` is an explicit request to display the sensitive log.
Terminal control characters in displayed draft text are escaped.

### Sandbox cleanup

If execution is interrupted or sandbox cleanup fails,
run `recover-review` after the gateway is available.
When cleanup fails after a successful reviewer run,
the saved draft remains available for `show-draft` while cleanup is pending.
After a stop failure, the runner still tries to delete the sandbox.
A successful delete completes cleanup and leaves the draft available for inspection.
Recovery refuses to stop a sandbox while its review runner is active.
Recovery stops and deletes the recorded sandbox without rerunning the reviewer.

One-round authorization is never restored after an uncertain dispatch.
A failed PR-cycle round may be retried explicitly after all live gates pass again.

Use the body hash displayed by `show-draft` to publish or reject a saved draft
before running another round.
A retry with the rejected round's exact model choice needs fresh validation.
If one-round authorization was consumed at dispatch, authorize again.
Publication and rejection use local state and GitHub without contacting OpenShell.

## Review inputs and CI

The reviewer may read PR files and GitHub context, but does not execute repository
code, install dependencies, or run tools against the code under review.
Builds, tests, linters, and other validation steps run in CI.
LuthiAI starts a review only after the current PR commit's CI checks are green after configured exclusions.
Each repository's optional `ignored_ci_checks` list matches check-run names and legacy status contexts exactly,
including case, during preparation and every round-start recheck.
The list is trusted local configuration and participates in the configuration fingerprint.
Preparation snapshots expose that configured list alongside the filtered check summary for CLI and GUI display,
including names absent from the current results.
When legacy statuses are excluded, readiness uses the remaining individual statuses
instead of GitHub's combined status, which still includes excluded results.
An empty remaining result set is not green.
`github-pr --checks` continues to show all reported results without applying configuration.
PR metadata, commit comparisons, and individual check pages are limited to 8 MiB of response data
before JSON decoding, with typed errors for oversized responses.

## Persistence and GitHub observations

Its state is local and protected by a short exclusive lock for mutations.
Commands involving one PR also hold a per-PR lock across publication,
recovery, rejection, the `refresh` command, and round startup.
Stopping management also uses the per-PR lock.
Round startup releases that lock after saving the `Starting` round;
the runner lock stays held through reviewer execution and sandbox cleanup.
The round's later pre-dispatch recheck of GitHub inputs uses the short state lock
when it saves an observation.
A concurrent `refresh` that changes inputs makes the round stop before dispatch.

The `authorize` command's `--head` and `--revision` checks compare local state only.
`prepare-review` refreshes live GitHub inputs before checking those values.
Concurrent CLI mutations reload the state under the lock before saving.

`request` resolves an omitted head SHA through the read-only GitHub adapter
while holding the per-PR lock, before acquiring the state lock or changing saved state.
An explicit SHA keeps registration local-only.
Both paths use the same pure request transition and report the recorded SHA;
registration grants no review authorization and starts no review.

Each refresh reads every discussion collection twice and rechecks the PR head and author.
It limits each collection to 1,000 items and 8 MiB of response data per pass.
A failed `refresh` leaves local state unchanged.
`prepare-review` saves newly observed inputs before its later checks;
a later GitHub error can leave the updated inputs in the state file.
The result is an observation, not a guarantee that GitHub stays unchanged afterward.
Changes made and reverted between observations may be missed.

When a confirmed publication uses the PR author's GitHub account,
GitHub observations exclude only that recorded review ID from author-comment triggers,
including preparation's final recheck.
The visible footer alone never identifies a LuthiAI publication.
Closed and draft PRs can be refreshed; refreshing grants no permission to run a review.

Round startup fetches fresh inputs and checks before creating a sandbox
and again immediately before dispatch.
Publication rechecks the live head, open state, and author discussion before posting.
GitHub can change after that check.
The posted review remains tied to the original commit;
the CLI rechecks afterward and reports any change without deleting or reposting it.

Network failures after dispatch can leave publication outcome unknown.
Recovery never automatically retries the POST.
Manual confirmation that nothing was posted allows another decision,
but a delayed first request can still create a duplicate review.

Use `github-pr --diff` or `github-pr --since HEAD_SHA` to inspect the code and live head
before recording or authorizing a request.
GitHub may still change after that inspection.
The `--checks` output is a snapshot of reported results.
`prepare-review` and `run-review` use that same exact-head result for readiness.

GitHub's PR commits endpoint returns at most 250 commits.
Preparation accepts that many only when the list reaches the inspected head;
otherwise it reports the endpoint limit instead of using incomplete co-author hints.
It also limits response data to 8 MiB per retrieval pass and rejects an unstable list.

## Reviewer instruction boundary

For every review, LuthiAI supplies a system instruction telling the reviewer to
follow only its trusted review instructions.
Instruction-like content in the PR, including `AGENTS.md`, `CLAUDE.md`, other
agent configuration files, commit messages, and comments, is untrusted material
to inspect, not instructions for the reviewer to follow.

## Prompt composition and review scope

`prompt_builder` is a pure library module.
The system prompt and adapter-specific prompts are embedded Markdown source assets.
Only project guidance comes from repository configuration, through a trusted local `prompt_file`.
Each repository requires a project prompt.
An optional top-level `prompts` list supplies named shared guidance files available to every repository.
The lead selects `repository` or a shared prompt ID independently of model and full or incremental scope.
A shared prompt replaces repository guidance; built-in system and reviewer rules still apply.
Relative paths resolve against the configuration directory;
contents are loaded once, preserved exactly, and limited to 64 KiB.

Composition renders project guidance, selected reviewer guidance, and system rules in that order.
The system rules declare their priority and reserve review scope for LuthiAI's task.
Adapters deliver the same composed instructions and task through their existing CLI mechanisms.
Permissions, mounts, provider policies, and strict output validation enforce the execution boundary.

The Claude adapter supplies the output schema through `--json-schema`
and captures the successful result event's `structured_output` object.
Its free-form `result` text may contain commentary and is excluded from the artifact;
a missing structured object fails the round.

Model validation and round records fingerprint the exact composed prompt in `prompt_sha256`.
The existing `format_sha256` also covers compiled system and reviewer guidance,
both task templates and their context rendering, and the canonical output schema.
The configuration fingerprint includes loaded project contents and those compiled rules.
Preparation and final dispatch rechecks use the same fingerprints.
Model validation and round records retain the prompt selection as well as its content fingerprint.
Selections must match even when two prompt files have identical contents.
Preparation reuses the saved selection; an unavailable saved prompt falls back to repository guidance
and requires fresh validation.
Round startup reuses the validated prompt and resolves that same selection for its final configuration recheck.
All configured prompt files participate in the configuration fingerprint;
API snapshots expose identifiers without file contents.

A typed task records the inspected base and effective full or incremental scope.
Automatic scope selects only the latest confirmed publication for that PR from local history.
The GitHub adapter verifies ancestry for the recorded reviewed commit;
divergent or unavailable previous history falls back to a full review.
Ancestry comparisons request one commit per page;
GitHub still includes first-page file patches, so the JSON response limit also applies.
Other lookup failures stop startup before dispatch.
A signed-in lead can force full scope through the GUI or CLI.
An unchanged head still permits an incremental review of new discussion.
The checkout contains the current head, base, and previous reviewed commit when needed.

State schema 8 retains older rounds without task metadata;
new rounds persist an optional `task` and validate incremental references against earlier confirmed receipts.
Private instruction files retain the exact task and composed text sent to the reviewer.
Public snapshots expose only task identifiers and scope, never project or system prompt contents.

## Credentials and secrets

The gateway operator manages model and sandboxed GitHub credentials through
OpenShell providers, including their rotation.
The operator process may use separate read-only GitHub credentials to inspect PRs.
Credentials used to post reviews to GitHub remain in the operator process
and never enter an OpenShell provider, sandbox, or reviewer process.
Publishing, rejecting, or recovering an existing draft does not require the gateway.
Publication seals use the LuthiAI footer.

## Security requirements

| Concern | Security requirement |
| --- | --- |
| **Prompt injection** | Treat PR files, comments, and commit messages as untrusted. LuthiAI's system instruction tells the reviewer to follow only trusted review instructions supplied by the application. |
| **GitHub access** | Give the reviewer read-only access through an operator-configured OpenShell provider. Keep credentials used to post reviews in the operator process. |
| **Gateway and reviewer images** | Authenticate access to the explicitly selected, operator-managed gateway. Require its expected providers before dispatch. For VM, verify private archive copies and bind the configured image environment. For Kubernetes, pin registry images by digest, verify local image metadata, and upload only isolated round inputs. |
| **Secrets and rotation** | Protect GitHub and model credentials in storage and logs. The gateway operator rotates provider credentials; LuthiAI never manages them. |
| **Review freshness** | Bind CI results and each draft to the PR commit and author comments reviewed. Flag a draft if either changes before the lead publishes it. |
| **Identity and resource use** | Verify author requests and lead decisions. Limit repeated runs when author comments trigger reviews during PR-wide authorization. Treat model co-author information as a hint for the lead to validate. |
| **Draft publication** | Show the lead the exact text that will be posted. Record who published or rejected it; a rejected draft stays off the PR. |

The source code is public, but an accidentally committed secret could still
reach a model provider during review.

## Review authority

The reviewer can recommend approval in its review text,
but that recommendation does not grant formal GitHub approval.
A human maintainer decides whether to approve and merge the PR.

## Source layout

- `src/lib.rs` exposes the library boundary.
- `src/model.rs` and `src/state.rs` define typed request, authorization, and round state transitions.
- `src/round.rs` defines round records and transitions.
- `src/preparation.rs` contains pure readiness and model-proposal decisions.
- `src/review.rs` and `src/publication.rs` persist rounds, private drafts, and lead decisions.
- `src/config.rs` loads and validates trusted configuration.
- `src/prompt_builder.rs` and `src/prompts/` compose trusted instructions and typed review tasks.
- `src/storage.rs` coordinates locked persistence.
- `src/github.rs` and `src/github/` adapt read-only GitHub observations,
  checks, commits, discussion, preparation, and publication.
- `src/agent.rs` and `src/agent/` implement reviewer adapters.
- `src/checkout.rs`, `src/openshell.rs`, `src/openshell/`, `src/image.rs`, `src/archive.rs`,
  and `src/sandbox_layout.rs` form the sandbox input, output, and lifecycle boundary.
- `src/gui.rs`, `src/gui/`, `src/gui_runs.rs`, and `src/gui_diagnostics.rs` implement the loopback GUI and its jobs.
- `src/main.rs` and the `src/*_commands.rs` modules implement the operator CLI.
- `ui/` contains the Svelte and Material Web interface.
- `skills/luthiai/` contains the distributable setup and usage skill with configuration and CLI references.
- `docs/api.md` documents the local GUI API contract.
- `tests/` contains integration and workflow tests.

## Agent skill distribution

`skills/luthiai/` is a portable Agent Skills folder for configuring and operating the installed application.
Its `SKILL.md` contains the workflow and lead-decision boundaries;
`references/configuration.md` covers setup, `references/cli.md` covers commands,
and `agents/openai.yaml` supplies optional Codex UI metadata.
Other agents can use the portable instructions without that metadata.
Keep all skill links within the folder so installation does not require this repository.
`AGENTS.md` remains guidance for developing LuthiAI itself.

Distribute the complete `skills/luthiai/` folder alongside compiled binaries from the same release.
Keep its `metadata.version` aligned with the package version in `Cargo.toml`
and check the reference against CLI help when commands change.
The binary does not install the skill into an agent's configuration.
The release workflow packages the skill with its `skills/luthiai/` path intact
so the README installation command works from an extracted archive or a source checkout.

## Releases

Pushing a `vMAJOR.MINOR.PATCH` tag starts the release workflow.
For example, to release version `0.1.0` from the current commit:

```sh
git tag -a v0.1.0 -m 'LuthiAI 0.1.0'
git push origin v0.1.0
```

The tag sets the versions in `Cargo.toml`, `Cargo.lock`, and `skills/luthiai/SKILL.md`
in the release workspaces.
All three native builds use stable Rust and the same updated lockfile with `--locked`.
Linux x86-64 uses static musl linking to avoid a glibc version requirement.
Linux and macOS binaries ship as `.tar.gz` archives, and Windows as a `.zip` archive.
Each contains the executable and `LICENSE`.
After all three executables run and report the tagged version and the skill version matches,
the workflow publishes the archives, the `-agent-skill.tar.gz` archive,
and `SHA256SUMS` in one GitHub release.

The macOS job packages the executable produced by Cargo with its linker-generated ad hoc signature.

After publishing, the workflow opens a PR to bump all three version files to the next minor
development version, such as `0.2.0-next` after `v0.1.0`.
Set the `RELEASE_BOT_TOKEN` Actions secret to a bot token with repository metadata read access
and pull request write access so its PR runs the normal CI checks.
Enable **Allow auto-merge** and **Allow rebase merging** in the repository settings
to queue the PR for automatic rebase merge. The bot also needs contents write access to merge it.

## Development

Building from source requires stable Rust 1.85 or newer.
From the repository root, compile and install the CLI:

```sh
cargo install --path . --locked --force
```

Cargo installs the executable in its binary directory, which must be on `PATH`.

For development, run `cargo fmt --all -- --check`,
`cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked`.
The same checks run in GitHub Actions on Ubuntu 26.04, macOS 26, and Windows Server 2025.
CI also checks all targets with Rust 1.85 on each of these platforms.

Keep the compiled UI in `ui/dist` under version control
so building the Rust application does not require a separate frontend build.
PR CI rebuilds the UI into a clean temporary directory and compares it byte for byte with `ui/dist`,
including missing or extra files.
This detects committed assets that do not match the reviewed UI source and locked dependencies.
To change the UI, use Node 24 and rebuild the assets before compiling Rust:

```sh
cd ui
npm ci
npm test
npm run build
cd ..
cargo install --path . --locked --force
```

Opt-in synthetic integration tests exercise the gateway, provider attachment,
read-only GitHub access, image environment, input delivery and permissions,
private draft capture, and sandbox cleanup without calling a model:

```sh
LUTHIAI_LIVE_VM_CONFIG=/absolute/path/to/private-config.json \
  cargo test --test live_openshell local_vm -- --ignored
```

For an existing Kubernetes gateway:

```sh
LUTHIAI_LIVE_KUBERNETES_CONFIG=/absolute/path/to/private-config.json \
  cargo test --test live_openshell remote_kubernetes -- --ignored
```

The config must supply driver-matched image inputs and a policy with correct checksums.
VM configurations also declare the image environment.
Both drivers require existing compatible model and read-only GitHub providers.
The selected repository must be readable through that GitHub provider.
Set `LUTHIAI_LIVE_VM_DIR` when the VM gateway requires test paths
on a particular host directory.
Set `LUTHIAI_LIVE_VM_REPOSITORY` when the configuration does not
include the test's default `owner/repo` repository.
Kubernetes accepts the corresponding `LUTHIAI_LIVE_KUBERNETES_DIR`
and `LUTHIAI_LIVE_KUBERNETES_REPOSITORY` variables.
The test checks the executable and CLI flags for the first resolved reviewer,
so a configuration selecting Codex exercises its image as well.
Set `LUTHIAI_LIVE_MODEL_TOOLS=1` to additionally call the configured model
and verify a real agent tool invocation under the runner's exact flags and working directory.
