# Foundry — Agent Guidance

## Project Overview

Foundry is an event-driven workflow engine for engineering automation. It consists of a Rust workspace with five crates:

- **foundry-sdk** — Stable SDK contract (Event, TaskBlock trait, Throttle, payloads)
- **foundry-engine** — Core event processing engine
- **foundry-blocks** — Task block implementations
- **foundryd** — Daemon/service binary (gRPC server, engine, task blocks, trace store)
- **foundry-cli** — CLI controller binary (gRPC client)

## How to Build

```bash
cargo build --workspace
```

## How to Deploy Locally

Install both binaries to `~/.cargo/bin/`:

```bash
./install.sh
```

Or individually:

```bash
cargo install --path crates/foundryd
cargo install --path crates/foundry-cli
```

On macOS, `install.sh` re-signs both binaries with stable ad-hoc identifiers
(`com.mojility.foundryd`, `com.mojility.foundry`) after the cargo install
step. This is required because cargo's default ad-hoc signature uses a
hash-derived identifier that changes on every rebuild, causing macOS TCC to
treat each rebuild as a brand-new app and re-prompt for Full Disk Access,
Documents, Desktop, OneDrive, etc. With a stable identifier, TCC grants
survive future rebuilds. **Always use `./install.sh` rather than running
`cargo install` directly on macOS** — invoking cargo bare will reset the
identifier and re-trigger morning Allow dialogs.

After the first install on a new machine, grant Full Disk Access to the
foundryd binary path in System Settings → Privacy & Security → Full Disk
Access. The path depends on install method:

- `~/.cargo/bin/foundryd` for `./install.sh` installs
- `/opt/homebrew/bin/foundryd` (Apple Silicon) or `/usr/local/bin/foundryd`
  (Intel) for `brew install foundry` installs

This is a one-time grant per install path that persists across rebuilds
because the identifier is stable. The CI release workflow (`release.yml`)
applies the same re-sign step before tarballing, so Homebrew-distributed
binaries inherit the stable identifier as well.

Re-run after making changes to pick up the latest version.

Start the daemon:

```bash
foundryd
```

Only one `foundryd` runs per Foundry home. Before any recovery sweep, store
seed/merge, scheduler start or event emission, the daemon binds its listen
address and takes an exclusive advisory lock (`flock`) on
`~/.foundry/foundryd.lock` (override: `FOUNDRYD_LOCK_PATH`), writing its pid
into it. If the address is in use or the lock is held, it prints one line naming
the running daemon's pid when known, exits non-zero, and changes nothing on
disk. The start-up sweeps (settle `running` items `failed` / `daemon restarted`,
close interrupted maintenance cycles) assume no other daemon is alive, so they
must never run in a second process.

`foundryd` takes no arguments. `foundryd --version` / `-V` and `--help` / `-h`
print and exit 0 without taking the lock, binding, touching any store or
starting anything — they are safe beside a live daemon. Any other flag or
argument is a usage error (non-zero exit). To check the installed version,
`foundryd --version` and `foundry --version` are both harmless.

### Production and development daemons

`foundryd` on `mojility-ops-01` is **production Foundry**. It runs the
nightly, the sentinels, the work-item ledger and every registered project's
tasks and campaigns. Reach it over SSH: `ssh mojility-ops-01 foundry
queue`. The daemon on the Mac (`com.mojility.foundryd` under launchd, its own
`~/.foundry`) is the **development daemon**. An inherited
`FOUNDRY_DAEMON_ADDR` can target production. Pass
`--addr http://127.0.0.1:50051` explicitly for Mac sandbox commands.

The development daemon is synthetic. Its registry holds only sandbox projects
under `~/.foundry/sandbox/`, seeded by `scripts/dev-home.sh`: today
`sample-rs`, a zero-dependency Rust crate with a charter, three gates, one
test and its own local bare origin, so tasks land, preserve, resume and clean
up branches without credentials. It reads no Operations event intake and
writes no audit or digest into the Operations repository. Never register a
real project with it. Its launchd plist carries only
`FOUNDRY_OPS_EVENTS_DIR=~/.foundry/sandbox/events`.

Work on Foundry itself happens on the Mac and is promoted to ops-01
(Stacey, 2026-10-10):

- Build and run changes here first: `./install.sh`, reload the Mac daemon
  with the `launchctl` pair under "CI / Release", then prove the change
  against the sandbox: `foundry validate sample-rs`, a `foundry task
  sample-rs "…"`, a `queue resume`. A wiped or new home is one
  `scripts/dev-home.sh` away.
- The daemon resolves agent CLIs from the plist's `PATH`, not from your
  shell's. On this Mac that means `/opt/homebrew/bin/codex` (the Homebrew
  node's global), while an interactive shell under nvm may resolve a
  different copy. Update the one the daemon sees
  (`/opt/homebrew/bin/npm install -g @openai/codex@latest`) and check with
  `PATH=<plist PATH> sh -c 'codex --version'`. A model "not supported" error
  from a task that works in your shell is this, not the account. (Found
  2026-10-10: the daemon ran 0.157.1 while the shell ran 0.162.1.)
- Promote by the manual release procedure under "CI / Release". The quiet
  point is made, not found: `foundry pacing drain` on ops-01 holds every lane
  and waits for running work to settle, the restart follows, and
  `foundry pacing resume --lane all` lifts the hold. Do this outside the configured nightly maintenance window
  (02:00 in the daemon timezone).
- **Never dispatch a `foundry task` or a campaign against the `foundry`
  project on the production daemon.** A Foundry change produced by production
  Foundry means a daemon restart under other projects' running work, and a
  defective change breaks the executor for every project at once. Foundry
  development is a session on the Mac, with the stack's craftsperson agent,
  landing on `main` by ordinary commits. The nightly dependency maintenance
  of the `foundry` registry entry on ops-01 is unaffected: it lands dependency
  commits and restarts nothing.

The same split holds for anything that must be deployed onto ops-01's daemon
host: design and iterate on the Mac, promote at a quiet point.

### Linux daemon setup

For Linux infrastructure, install the release tarball binaries to
`/usr/local/bin` and run `foundryd` as the operating user via a user-level
`systemd` service. Do not run `foundryd` as root; it needs the same GitHub,
agent CLI, repo checkout, and `~/.foundry` state as the user who owns the
workspaces.

To keep Foundry's state on a data disk rather than the root filesystem, set
`FOUNDRY_HOME` (for example `FOUNDRY_HOME=/srv/work/foundry`) in
`~/.config/foundry/foundryd.env` and in the operating user's shell profile.
Worktrees, evidence, traces, events and the ledger then all live there. Move an
existing home only while the daemon is drained and stopped; the procedure is in
`systemd/README.md` under "Put Foundry state on a data disk".

See `systemd/README.md` and `systemd/foundryd.service`.

## Quality Gates

Run all of these before considering work complete:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='env TMPDIR=/nonexistent PATH=/nonexistent' \
  cargo test --workspace --lib --bins --tests --no-fail-fast
cargo test --workspace --doc
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo deny check
mdbook build book
```

The first five and `cargo deny check` are exactly what
`.github/workflows/ci.yml` runs — **keep this list and that workflow in sync**. The doc check is easy to forget and fails the
build on things the other gates accept, notably a public item whose doc comment
links to a private one (`rustdoc::private_intra_doc_links`). Passing the first
four locally is not evidence CI will be green.

`cargo deny check` and `mdbook build book` are required before
a release, since the release contract covers dependencies and the book.

Read and write files through `foundry_sdk::files`, so tests can use
`foundry_sdk::test_support::MemoryDir` instead of the disk. Tests that run real
Git or a shell still need a real directory and an unpaused Tokio clock; see
"Files in memory" in `book/src/guide/writing-task-blocks.md`. A test that needs
Git's state runs on `foundry_sdk::test_support::MemoryGit`. A CLI command is
tested in process: its `*_with` function takes a client of the real
`FoundryService`, with no socket.

No gate test may need a process, a socket or a real directory. The third
command above runs the gate's tests where neither a temporary directory nor a
program on `PATH` exists, so those that need one fail. The runner variable is
named after the build target: on an Apple Silicon Mac it is
`CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER`. `cargo test --workspace` runs the
same tests and the doctests without that check.

The check does not see sockets, absolute paths such as `/bin/sh`, or use of the
real clock, so look for those in review.

A test that needs a real tool is an integration test: mark it
`#[ignore = "integration: <what it needs>"]`, and only after its decision is
proved without I/O.

The integration suite is not a gate. `.github/workflows/integration.yml` runs it
every night, and on demand (`gh workflow run integration.yml`). GitHub mails a
failed scheduled run to whoever last edited its cron expression. Run it yourself
before a release:

```bash
cargo test --workspace -- --ignored --skip installed_claude --skip live_bun --skip live_npm --skip live_python
```

The skipped tests need a signed-in Claude Code or a package registry.

## Event Naming Conventions

All event types follow a disciplined taxonomy with four suffix categories:

| Category | Suffix | Meaning | Examples |
|----------|--------|---------|----------|
| Command | `*Requested` | Intent — someone or something wants action taken | `ProjectIterationRequested`, `ProjectMaintenanceRequested`, `ReleaseRequested`, `PipelineCheckRequested`, `MaintenanceSummaryRequested` |
| Lifecycle start | `*Started` | A multi-step operation began | `MaintenanceCycleStarted`, `ProjectRunStarted`, `StrategicCycleStarted`, `InnerIterationStarted`, `RemediationStarted` |
| Lifecycle end | `*Completed` | An operation finished (check payload for success/failure) | `MaintenanceCycleCompleted`, `ProjectRunCompleted`, `ProjectIterationCompleted`, `PreflightCompleted`, `GateResolutionCompleted`, `MaintenanceTriageCompleted` |
| Domain fact | Specific past participle | A meaningful domain event where the verb adds clarity over `*Completed` | `VulnerabilityDetected`, `MainBranchAudited`, `ProjectChangesPushed`, `PipelineChecked`, `WorkItemSettled`, `TrunkCiChecked` |

Rules:

- **Commands are always `*Requested`** — never `*Triggered` or other verbs for intent events.
- **`*Completed` is the default** for lifecycle endpoints. Use a specific past participle only when it adds domain meaning (e.g., `VulnerabilityDetected` says more than `ScanCompleted`).
- **`*Started`/`*Completed` must pair** — if you add a `*Started`, there must be a corresponding `*Completed`.
- **Noun form for compound prefixes** — use `ProjectIterationCompleted` (noun), not `ProjectIterateCompleted` (verb).
- **Payload boolean results use `success`** — not `passed`, `ok`, or other variants. The one exception is the `passed` field on individual gate results (where "passed" is domain-specific to gates).

The work-item ledger's seven event types are the owner-specified exception to
the `*Started`/`*Completed` pairing rule:

| Event | Meaning |
|-------|---------|
| `work_item_submitted` | A unit of work entered the ledger; paced work arrives `queued` with the reason it waits |
| `work_item_started` | An agent started on a ledger item (for paced work, the scheduler emits it) |
| `work_item_settled` | A ledger item reached a settled state, with its disposition |
| `work_item_cancelled` | An operator, or the item's own campaign, stopped a ledger item |
| `work_item_disposed` | Foundry removed, or failed to remove, a settled item's worktree and task branches; the disposition records what was left |
| `work_item_held` | An operator took a queued item out of the scheduler's hands |
| `work_item_released` | An operator returned a held or dependency-blocked item to the queue, or the scheduler returned a dependency-blocked item whose dependencies have all landed |

The pacing stage adds `pacing_paused` and `pacing_resumed`, emitted for the
project `system` with `lanes`, `paused` and `operator_origin`.

`WorkItemStarted` pairs with `WorkItemSettled` rather than a
`WorkItemCompleted`, because an item does not *complete* — it settles, into a
state that may still hold an obligation (`preserved`, `needs_decision`,
`failed`). `WorkItemCompleted` would report unfinished work as finished.

## CLI Commands

| Command | Purpose |
|---------|---------|
| `foundry iterate <project>` | AI-assisted quality improvement cycle (legitimate no-op is a success when plan agent sets `correctionNeeded: false`) |
| `foundry task <project> "<description>" [--agent <provider>] [--origin <text>] [--after <id>]... [--not-before <RFC3339\|duration>] [--continues <id>]...` | Run one isolated, evidence-reviewed coding task and return a typed verdict. `--origin` records a free-text operator note on the work item, beside the CLI client's hostname. `--after` waits for that item to settle landed; `--not-before` sets the earliest start. `--continues` records lineage to an open item of the same project, which settles landed as superseded when this task lands, transitively through that item's own `resumes` and `continues` (`WorkItemStore::settle_lineage`). The task is recorded `queued` and started by the pacing scheduler |
| `foundry campaign add\|list\|show\|advance\|pause\|resume\|decide\|edit\|complete\|cancel` | Manage durable objectives that derive one task at a time from live state, close on owner-verified evidence, or stop outright. `add` and `edit` print the done gates run once against trunk |
| `foundry deps <project> [--policy patch\|minor\|major]` | Show outdated dependencies, the maintain brief under the project's update policy, and what the majors lane would dispatch; changes nothing |
| `foundry scout <project>` | Detect intent drift without changes |
| `foundry validate <project>` | Check quality gate health |
| `foundry run` | Full maintenance across registered projects (the nightly schedule is now driven by the `nightly-maintenance` sentinel inside `foundryd`) |
| `foundry gates <project>` | Auto-discover quality gates |
| `foundry pipeline <project>` | Check GitHub Actions pipeline health and auto-remediate failures (CheckPipeline → RemediatePipeline) |
| `foundry release <project> [--bump patch\|minor\|major]` | Agent-driven release workflow (ExecuteRelease → WatchPipeline → InstallLocally) |
| `foundry queue [show <id>\|open] [--source <kind>:<ref>]` | Read the work-item ledger: what is running, queued, stopped (by who settles it: `Needs you`, `Foundry is on it`, `Kept`) and the newest 20 settled items; `--source` lists one dispatcher's items (`campaign:<name>`, `sentinel:<name>`, `operator:<host>`, `work_item:<parent id>`); `--json` and `--offline` supported. Read-only |
| `foundry queue reconcile [--prune-branches]` | Run the canonical reconciler now through the daemon and print this invocation’s digest; no offline fallback. `--prune-branches` deletes orphan `foundry-task/*` branches origin's registered branch contains |
| `foundry queue resume <id> [--origin <text>] [--after <id>]... [--not-before <when>]` | Resume preserved work through a linked, queued continuation; daemon required |
| `foundry queue answer <id> [--option <option-id>] [--text <words>]` | Answer a question from `Needs you` with one of its options, in words, or both; daemon required |
| `foundry queue close <id> --reason <text> [--origin <text>]` | Discharge preserved/needs_decision/failed items via the daemon; Foundry then disposes of their worktree and task branches |
| `foundry queue cancel <id> [--origin <text>]` | Cancel submitted/queued/held items via the daemon |
| `foundry queue hold <id> [--origin <text>]` | Take a queued item out of the scheduler's hands until released |
| `foundry queue release <id> [--origin <text>]` | Return a held item, or one in needs_decision over a dependency, to the queue |
| `foundry pacing show [--json] [--offline]` | The pacing stage: limits in force, running items per repository, waiting items with reasons, paused lanes |
| `foundry pacing pause\|resume [--lane interactive\|campaign\|maintenance\|all] [--origin <text>]` | Stop or allow new starts in a lane; persisted, in force after restart; emits `pacing_paused`/`pacing_resumed` |
| `foundry pacing drain [--timeout <duration>] [--origin <text>]` | Pause every lane and wait until nothing is running; exit 0 idle, exit 1 on timeout naming what still runs |
| `foundry emit <event>` | Raw event emission for advanced use |

### Initiative commands

Initiatives group member campaigns under one outcome. All online
initiative and finding reads and mutations use typed gRPC and the daemon's
campaign store. Explicit `--offline` recovery uses the same store API and
existing guard. Never parse or mutate the store file directly.

- `foundry initiative add <definition.json>`, `list`, `show <name>`.
- `foundry initiative advance <name> [--member <name>]`.
- `foundry initiative hold <name> --member <name> --reason <text>`;
  optional repeated `--until <member>:<milestone>` waits for proven milestones.
- `initiative relay <name> --finding <id> --member <name>`,
  `ask <name> --question <text> [--member <name>]` and
  `dispatch <name> <project> <objective> [--member <candidate>]`.
- `initiative milestone <name> --member <name> --milestone <name>`
  records owner-verified proof with repeated `--evidence <ref>`.
- `foundry initiative decide <name> --decision <text> [--member <name>]...`
  accepts `--add-cycles N` for the shared budget. It records one decision and
  fans it into every member that can still act (staged, active, paused or
  escalated); completed and cancelled members are skipped, and naming one with
  `--member` refuses the whole decide. Changes arriving during formation force
  reformation.
- `foundry initiative complete|cancel <name> --reason <text>`.
- `foundry initiative brief set <name> <file>` and `brief show <name>`.
- `foundry finding add <definition.json>` and
  `finding list <initiative> [--member <name>] [--json]`.
- `foundry initiative derive` takes `--from et:goal:<id>|et:journey:<id>`
  and `--projects <a,b,c>`. It reads committed projections or the repository's
  et CLI. Optional `--authorized-by <owner>` defaults to the invoking user.
  It records staged candidates in Foundry and never changes Tracker state.

The initiative owns the cycle budget across members. `max_active_members`
defaults to two. Member owner questions and `after` prerequisites prevent
ineligible dispatch. `queue --source initiative:<name>` lists initiative work.
`queue open` collapses member escalation rows under an escalated initiative.

Foundry stores briefs under `~/.foundry/initiatives/<name>/BRIEF.md` and records
the SHA-256 hash. Definitions must omit `brief`; import content with `brief set`.
Formation and execution receive its path and hash. Findings
reach formation and continuations as a bounded section, newest first. Only an
actual landing consumes the finding for the member that saw it.

Campaigns and initiatives accept `providers` for `formation`, `execution` and
`review`. Explicit member stages override initiative stages. Omitted stages
inherit `agent_provider`. Execution requires a provider that declares writable
root enforcement. Claude uses per-invocation settings, `dontAsk`, a scoped
Edit allowance and an enabled OS sandbox without unsandboxed retries.
User/project settings, hooks and MCP tools cannot widen the invocation.
Worktrees stay under `~/.foundry/worktrees`. Read-only stages write only to
scratch space. Keep the live installed-Claude boundary test as evidence.

Slice 1 adds steering, the codebase audit and refreshed Tracker intent.
Slice 2 adds integration gates, campaign staging, outcome proposals and
owner-confirmed Tracker closure. Slice 3 caps shared questions, preserves their
earliest unanswered age and reports deferred member questions without losing them.
At the cap, steering advances eligible unblocked members or waits for the owner.
Questions older than one day and initiatives inactive for thirty days are digest
anomalies. The ops-visualizer Sources page places initiatives above campaigns and
submits member-scoped decisions through typed RPCs. Development stays on the Mac's
synthetic daemon; promotion to ops-01 needs Stacey's go-ahead.

`foundry initiative advance <name>` submits one outcome assessment and enables
steering after subsequent member settlements. `--member <name>` pins the next
advance and releases that member's owner hold. Steering chooses one typed
`advance`, `dispatch`, `hold`, `relay`, `ask`, `stage`, `done`, `escalate` or
`wait` action. The retained
`initiative_steered` fact includes the prompt, provider and decision.
Foundry computes the eligible members first and skips the agent when no action
can apply (outcome `skipped`). `wait` needs a reason and opens no question; use
`ask` only for an owner question. A hold or relay already in force is a
`no_op`. A guard's refusal is `rejected` and settles the steer `cancelled`, not
`failed`, so only genuine faults appear in `queue open`.

Queued formation, reserved admissions, running cycles and standalone tasks
count toward `max_active_members`; a completed or cancelled member counts only
while one of its cycles still runs.
`CampaignStore::occupied_member_slots` is the one place that counts occupancy.

Initiative decisions answer only explicit question IDs. Use
`foundry initiative decide <name> --question <id> --decision "<answer>"`.
Repeat `--question` for several questions. Without `--member`, answers reach
only the selected questions' members; `--member` can select a subset.
Other questions remain open, including questions for those same members.
Without `--question`, `decide` records binding policy and answers no questions.
Use `foundry initiative note <name> --text "<status>"` for observations.
Notes are durable, nonbinding context. They do not answer questions, resume
campaigns, release holds, change budgets, or request steering.
`initiative show` exposes open and deferred question IDs.
RPC clients must use `RecordInitiativeDecision` with explicit `question_ids`
to answer questions. Updated CLI decisions refuse older daemons without mutation.

Operational blockers use typed recovery, not owner questions. Campaign and
initiative `show` expose `recovery` with its ID, cause and exact detail.
Use `campaign recover <name> --recovery <id> --evidence "<what changed>"` or
`initiative recover <name> --recovery <id> --evidence "<what changed>"`.
An agent can request a recheck after an authorized operational correction.
The daemon reassesses under existing gates, questions, holds and budgets;
recovery records no owner decision and adds no cycles. A campaign pause stays.
New RPCs refuse older daemons without a decision or resume fallback.
Standalone operational blockers preserve work; use `queue resume <id>` after
correcting their prerequisite. `blocker.json` in the run's scratch directory can set `recovery_kind`
to `capability_unavailable`, `access_unavailable`, `environment_unavailable`,
`missing_evidence`, `unmet_precondition` or `runner_unavailable`.
Without that field, legacy blockers still represent owner decisions.

`initiative show` exposes computed `readiness` with typed blockers and exact
dependency evidence. Online reads check the current ledger and registry;
offline reads say `live: false`. This is admission readiness, not release or
deployment proof. A bare `after: ["producer"]` now requires the producer's
completed outcome. Use `producer:landed` for an intentional first-landing
prerequisite, or `producer:<milestone>` for exact recorded evidence. Partial
landings and notes never satisfy completion. Conditional `hold --until`
ends when all declared prerequisites have proof; indefinite owner holds stay.
Dependency waits require no owner decision, spend no cycle and leave unrelated
members eligible. Admission rechecks controls before starting work.

Shared cycles include initiative tasks. Use
`initiative decide --add-cycles N` to authorize more shared cycles. Once the
shared budget is spent, `initiative decide` without `--add-cycles` is refused
and records nothing. Member budget grants cannot exceed that total. Owner holds and shared questions block
ineligible work; milestone holds require explicit evidence.

The first steer audits Tracker candidates against registered codebases. Audit
findings retain checked paths and classify intent as `realised`, `partial`,
`absent` or `misplaced`. Each steer refreshes intent from the supplying repo;
that repo need not be a registered writable target. Withdrawn intent stops its
owned work gracefully. Realised intent records a close proposal without an ET
write. Slice 2 checks integration evidence, stages campaigns for uncovered work
and proposes completion for owner confirmation.

Only one assessment runs per initiative. Changed store or trunk evidence
invalidates output. Durable pending actions recover on restart without double
spending or dispatch. A steering hold, relay, ask, escalate or stage that
changes state but dispatches nothing, and a hold or relay already in force
(`no_op`), requests exactly one follow-up assessment when the recomputed
precheck still lists an eligible member. The follow-up
carries `follow_up_of` (the earlier steer id and step) on its request, steering
record and `initiative_steered` fact, and never requests another. Wait,
skipped, rejected, stale and failed passes request none (a stale pass requests
a fresh one instead), and a queued, running or coalesced assessment for the
initiative absorbs the request. Settlement wakes steering in
`DurableWorkAdmission::complete`, after cleanup and ledger accounting: always
after an accounted cycle result or a standalone initiative task, and after any
other successful member advance (escalated, stood down, finished, or, when a
steer issued it, dispatched a cycle) only when it left its member no longer
eligible while
`steering_eligible_members` (the steer's own precheck, computed without the
settled advance's item and slot reservation) lists another member. A queued or
running cycle holds its member's slot, so steer-issued formations fill slots up
to `max_active_members` one member per settlement and the chain stops when
nothing is eligible.
Initiative status `escalated` gates nothing: only open and deferred questions
block the members they name, and a full question surface blocks nobody. Existing initiatives remain passive until explicitly advanced.

Optional `provider_pairings` explicitly alternates stage maps. Member stage
overrides remain binding, and continuations retain their admitted pairing.
Without that setting, Foundry keeps the configured stage providers.

### Initiative outcome evidence

Changed boundaries need producer and consumer verification of the same versioned
executable contract set in their required gates. Keep contract identity, tested
commits and both verification results in outcome evidence. Cover relevant errors,
optional fields and supported versions. Mocks each side writes independently
of the other do not establish that two services agree; cross-service doubles
derive from the verified contract set. Coordinate missing verification within
authorized repositories.
Integration gates also check wiring and the user's full journey. The prompt
reminder is guidance; no contract verifier or required evidence field is added.

`TEST_DESIGN_GUIDANCE` in `crates/foundry-blocks/src/blocks/agent_helpers.rs`
is the one statement of how agents design and judge tests. Formation
(`advance_campaign::decision_prompt`), task execution
(`execute_plan::task_prompt_suffix`), task review (`review_task`) and
initiative steering (`steer_initiative/packet.rs`) all include it. The
boundary is the project's public API, not a real network; unit and library
tests stub I/O in process. It defines temporal and ordering coupling (an
outcome that depends on real elapsed time, scheduling or ordering, including
which of two concurrent outcomes comes first and shared state under parallel
runs) as a defect, with the remedy: an injected clock the test sets and
advances, and explicit ordering. It pre-authorizes internal (non-public)
clock, sleeper, transport and scheduler seams that remove coupling, provided
the public API and default production behaviour are unchanged and no
dependency is added: no owner decision, no escalation. Formation, execution
and review each add one sentence applying that authorization (review accepts
the seam and still rejects an unlicensed public API change); the stage tests
assert `SEAM_AUTHORIZATION_PHRASES`. Change the rule there, never by rewording
one stage.

Initiative integration gates use `done_evidence` entries of kind `gate`, with
`command`, optional `host`, `required` and repository-relative `artifacts`.
Derivation accepts a JSON array of gate definitions with
`--integration-gates <file>` and retains Tracker's outcome reviews.
The default host is the daemon's host. Named remote hosts use SSH and their
online registry API. Foundry fetches and fast-forwards registered trunks,
then creates disposable copies named after each registered project.
Commands and artifact paths start at the shared parent directory.
`foundry capture` retains stdout and stderr. Results retain host, trunk commits
and log references. Missing artifacts or failed updates cannot pass a gate.
Failures become initiative findings.
A steer reserves every initiative repository only if free
(`reservation_if_free`). Pacing never holds the steer for them. When it starts,
it takes all of them if all are free, otherwise none, and the scheduler clears
an untaken reservation from the record. A steer that starts without them runs
beside member work, skips integration entirely (no sync, gate, result or
finding) and records the reason as `integration_skipped` on its steering record
(`initiative show` prints it).

Steering can `stage` a validated campaign within the initiative's projects.
It becomes a member under the existing shared authorization and budget.
Staging does not start an execution cycle.
A `done` action supplies evidence for every outcome review.
Passing required integration gates and current intent are enforced in code.
The initiative stays open until the owner confirms with
`initiative complete <name> --reason <text>`.
Changed trunks, intent or owner policy require a fresh assessment.

For derived initiatives, confirmed completion invokes `et close` from the
supplying repository for verified interactions, then the goal when its
children and success criteria are satisfied. Closure receipts survive partial
failure and restart. Failed closure leaves the initiative open.
Offline recovery cannot bypass outcome evidence or write Tracker state.
Cancellation never closes Tracker. Development stays on the Mac; promotion
still requires Stacey's go-ahead.

### Executive self-healing

`crates/foundryd/src/service/executive/` settles stopped work under standing
authority. `book/src/guide/executive.md` states the rules for operators.

- `obligations::Facts::sense` is the one place that decides what Foundry owes. It
  is pure: ledger, campaigns, registry, policy and what each failed maintenance
  run's trace proved. One chain of continuations is one obligation under its
  root item, and one journal record with a deterministic id.
- `heal.rs` repairs, `decisions.rs` answers standalone escalations, `reply.rs`
  carries out the owner's answers. Every attempt, decision and answer is reserved
  in `executive.json` before it is dispatched, and its trace is derived from the
  record, so a restart never dispatches twice.
- Failed maintenance is an obligation only when a `gate_verification_completed`
  event with workflow `maintain` left required gates red
  (`maintenance::run_failure`), or when the project has `maintain` disabled. A
  run that stopped at the iterate preflight is left to the next nightly.
- Executive work items and decisions name `campaign::EXECUTIVE_AUTHORITY`, never
  a host or a person. `Campaign::record_executive_decision` holds the decision's
  transition rules.
- `executive-policy.json` beside the ledger: `self_heal` (true),
  `self_heal_excluded_projects` ([]), `max_active_repairs` (2),
  `campaign_settlement_recheck_projects` ([]). Malformed means no autonomous
  action. The production daemon must exclude `foundry`, because no task may run
  against it there.
- Every stopped item has one holder: `foundry`, `owner` or `kept`
  (`WorkItem.care`). `placement.rs` (`Facts::place`) is exhaustive and part of
  `sense`: what is no obligation is overtaken or closed, held with a true next
  step, or behind another stopped item. Never write a next step that no code
  path carries out. A new `WorkItemKind` or recurring root needs a place there.
  Work Foundry may not touch (policy, skipped or unregistered project) is the
  owner's.
- `care.rs` keeps the last pass's answer in memory for `ListWorkItems` and
  `GetWorkItem`; reads touch no executive file. An answer holds for the exact
  state, settle time and reason the pass saw; otherwise the item reads
  `Foundry has not looked at this yet.` It is never written to the ledger.
- A pass that changes the care of any stopped item sends one
  `executive_investigation_updated` on Watch with empty `investigation_id` and
  `state` and the ids in `work_item_ids`; none when nothing changed.
- A failed `workflow` that a later landed run of the same root, project and
  campaign or initiative did again settles `landed`
  (`WorkItemStore::settle_overtaken`). Failed releases,
  remediations and other runs no schedule repeats are asked about, one record per
  project and root type, at most three such questions open at once
  (`heal::OPEN_ASKS`). Foundry never repeats a release by itself.
- An active standalone campaign never stands still unseen. An advance settles
  `landed` even when it only records a recovery, so `sense` reads the campaign
  store and not just stopped items. A pending recovery is `Need::Recover`, keyed
  `recovery:<name>:<cycles_completed>`: each failed recheck records a new
  recovery id, so never key on that. `obligations::can_pass` names the kinds the
  executive rechecks by itself (15 minutes after `recorded_at`, then one hour,
  under `ATTEMPTS`); every other kind asks at once. A recheck resolves the
  recovery and then advances under the reserved trace; a crash between the two
  heals because a resolved recovery with no later work is still owed. It records
  no owner decision.
- An active standalone campaign with a completed cycle, budget left and nothing
  in flight is `Need::Advance`, keyed `advance:<name>`, whether or not an item
  stopped. "Leave it" on either need pauses the campaign. One campaign has at
  most one of these obligations.
- No failure waits for a schedule forever. After `UNEXPLAINED_RUNS` (3) failures
  in a row of one root type and project, the next scheduled run is no longer
  promised and the owner is asked. `Facts::failed_in_a_row` counts back to the
  last good run or the owner's last close; items the executive closed itself
  still count. Three good nights without a clean audit do the same for an open
  advisory, and three nights that never reached maintenance start a repair.
- A failed run that only reads and that no schedule repeats is closed ten
  minutes after it settled. `placement::only_reads` is the one list of those
  root types; a type it does not name is asked about. The nightly summary is not
  on it, because it also starts major upgrades. A supply-chain scan counts only
  when it reserved no projects, which means that auto-fix was off.
- The RPC contract is `contracts/executive-v2.json`, shared with ops-visualizer.

### Campaign commands

Campaign agents must not have clock-time limits. Bound content or token size
instead. Elapsed time is diagnostic evidence, not a spending limit.
Campaign reassessment is a core design feature, defined in `CHARTER.md` and
`book/src/guide/campaigns.md` under "Why campaigns reassess scope". After each
implementation cycle, reassess the full remaining mission using actual
implementation experience, reviewer findings, preserved work, and current evidence.
Allow that knowledge to change the next objective, priority, or decomposition
within the mission and owner constraints. Do not replace this loop with a fixed
task queue or automatic replay of reviewer gaps. Evaluate efficiency by the
quality of the resulting decisions and learning handoff. Session counts and
assessment token volume alone do not establish waste. Preserve this loop when
changing campaign dispatch, budgets, prompts, or context compaction.

Campaign commands are daemon-authoritative in normal online use. `add`, `list`,
`show`, `advance`, `pause`, `resume`, `decide`, `edit`, `complete`, and `cancel` go through
`foundryd` via typed gRPC so reads and writes all observe the daemon-owned
campaign state. Pass `--offline` only for explicit recovery when the daemon is
stopped and you intentionally need direct file access.

The status transition rules for `pause`/`resume`/`decide`/`edit`/`complete`/`cancel`/
`advance` live in exactly one place, `foundry_sdk::campaign::transition`
(`crates/foundry-sdk/src/campaign/transition.rs`); `--offline` differs from the
online path only in transport and event emission, never in which transitions
are legal.

| Command | Daemon required? | Notes |
|---------|-----------------|-------|
| `foundry campaign add <definition.json>` | Yes (or `--offline`) | Adds via `AddCampaign`; unreachable daemon is an error unless `--offline` is set. After the save, the daemon runs each gate done-evidence item once in the registered project path through its injected `ShellGateway` and `foundry_blocks::campaign_gates::run_done_gates` (formation's runner), outside the store lock, and returns `gate_probes` (name, verdict, exit code, bounded output, logs) or `gate_probe_error`. A failing gate never refuses the add. `--offline` runs no gate and says so |
| `foundry campaign list` | Yes (or `--offline`) | Reads daemon-owned campaign state via `ListCampaigns`; `--offline` reads the file directly |
| `foundry campaign show <name> [--json]` | Yes (or `--offline`) | Reads daemon-owned campaign state via `GetCampaign`, then lists the campaign's cycles from the work-item ledger via `ListWorkItems` with the campaign filter `campaign:<name>`, including initiative-owned cycles by their retained member identity (never by trace inference); `--offline` reads both files directly. An escalated campaign prints its `open_escalation` (reason, time, cycles, the agent's question and choices), and every campaign prints its owner options as command lines from `foundry_sdk::campaign::owner_options`. The reason comes from the campaign record; an escalation older than the record is recovered from the newest `campaign_escalated` event (`--offline` reads `FOUNDRY_EVENTS_DIR` through the same `resolve_open_escalations`). `--json` emits one object with `open_escalation`, `owner_options` and `cycles` |
| `foundry campaign advance <name> [--origin <text>]` | Yes | Dispatches via `AdvanceCampaign`; there is no offline advance fallback. `--origin` records a free-text operator note on the dispatched cycle's work item, beside the CLI client's hostname. Returns promptly while any campaign forms: formation holds the campaign store lock only for short read and write sections, never across its agent, and applies its outcome only to an unchanged record. A campaign stopped before or while it forms makes the advance stand down (`campaign_advance_completed` with `decision: "stood_down"`), which settles its work item `landed`; a campaign edited while it forms is formed again from the edit, at most three formations, then the advance fails. A duplicate is a no-op: when the campaign already has an advance or a cycle submitted, queued, held or running (ledger, or the workflow tracker before admission), nothing is dispatched, the response's `in_flight` names that work, and the CLI prints it and exits 0. The check and the dispatch share the store lock, so two simultaneous advances yield one workflow. The CLI follows only its own advance's trace |
| `foundry campaign pause <name>` | Yes (or `--offline`) | Mutates via `PauseCampaign`; unreachable daemon is an error unless `--offline` is set |
| `foundry campaign resume <name>` | Yes (or `--offline`) | Mutates via `ResumeCampaign`; unreachable daemon is an error unless `--offline` is set |
| `foundry campaign decide <name> …` | Yes (or `--offline`) | Mutates via `DecideCampaign`; unreachable daemon is an error unless `--offline` is set. Records a binding owner decision on an active, paused or escalated campaign. Active and paused keep their status and refuse `--add-cycles`; escalated returns to active and may add cycles. A repeat of the latest decision is refused (retry safety); staged and terminal campaigns refuse |
| `foundry campaign edit <name> --done-evidence <file> --reason "<text>"` | Yes (or `--offline`) | Mutates via `EditCampaign` (`Campaign::amend_done_evidence`). The file is a JSON `done_evidence` array; it must pass `Campaign::validate` (invalid: INVALID_ARGUMENT). Needs a non-empty reason and `authorized_by`; completed and cancelled refuse, and evidence equal to the current evidence is refused (retry safety). Appends an owner decision `Done evidence amended: <reason>` whose `done_evidence_amendment` keeps the previous and replacement evidence. Escalated returns to active with no cycles added; other statuses keep theirs. No event is emitted, as for `decide`. Returns trunk gate probes exactly as `add` does |
| `foundry campaign edit <name> --formation-prompt-bytes <n> --reason "<text>"` | Yes (or `--offline`) | Mutates via `EditCampaign` (`Campaign::change_formation_prompt_limit`). Excludes `--done-evidence`; exactly one is required (both or neither: INVALID_ARGUMENT; an older daemon refuses the empty evidence JSON). Same reason, owner and terminal-status rules; zero is INVALID_ARGUMENT, the current limit is refused. Appends `Formation prompt limit changed from <old> to <new> bytes: <reason>` and changes nothing else: escalated stays escalated, a pending recovery stays pending, no gate probes. An over-limit prompt (`FormationPromptOverLimit`) records `unmet_precondition`, never `runner_unavailable`; after the edit, `campaign recover` plans again. Default `DEFAULT_FORMATION_PROMPT_BYTES` (65536); a stored limit is never migrated |
| `foundry campaign complete <name> …` | Yes (or `--offline`) | Mutates via `CompleteCampaign`; unreachable daemon is an error unless `--offline` is set; refused (FAILED_PRECONDITION) while the project has an open trunk CI follow-up |
| `foundry campaign cancel <name> --reason … [--now] [--discard-work]` | Yes (or `--offline`) | Mutates via `CancelCampaign`. Terminal and non-resumable, and unlike `complete` it does **not** require `authorized_by`. `--now` aborts the in-flight workflow and kills the running agent, then `DisposeCampaignWork` keeps the cycle's work: its item settles `preserved` (`failed` if preserving failed) with owner action `campaign_cancel`, which `SettleCarriedCampaignWork` never closes, and the CLI waits for that settlement (Watch opened before the RPC, `aborted_work_item_id` in the response) and prints it. `--discard-work` requires `--now` and settles the item `cancelled`, which Dispose Cancelled Work disposes of. `--offline` is graceful-only — `--offline --now` is refused, not downgraded |

> **Note for scripts/automation**: without `--offline`, online `foundry campaign add/list/show/advance/pause/resume/decide/edit/complete/cancel` commands do not silently fall back and surface stable typed gRPC status errors instead. `list` and `show` render the daemon response directly, never read the client-side campaign file, and if `FOUNDRY_CAMPAIGNS_PATH` is absent the online path leaves it absent. If `foundryd` is not listening, the online commands fail and leave any existing client-side campaign file untouched byte-for-byte. Online `pause`/`resume`/`decide`/`edit`/`complete`/`cancel` are also persistence-atomic: if the daemon cannot save the campaign store, the RPC returns `INTERNAL`, leaves the daemon-owned store unchanged in memory and on disk, and `CompleteCampaign`/`CancelCampaign` do not emit a terminal event.

### Queue commands

`foundry queue` is the operator-facing read of the daemon-owned work-item
ledger. The overview, `show` and `open` are read-only — they change no item and dispatch
nothing. Order comes from the daemon's `ListWorkItems`
response; the CLI groups by state, and stopped items by `care`, and never re-sorts. The 20-item cap applies to
the settled group alone.

| Command | Daemon required? | Notes |
|---------|-----------------|-------|
| `foundry queue [--source <kind>:<ref>]` | Yes (or `--offline`) | Renders `ListWorkItems` in groups: running, queued (`submitted`/`queued`/`held`), stopped (see `queue open`), and the newest 20 settled (`landed`/`cancelled`). `--source` is the RPC's exact-match source filter (also on `open`, before or after it); an unknown kind is INVALID_ARGUMENT. `campaign:<name>` also selects that campaign's escalation; `initiative:<name>` selects its initiative escalation. Other kinds select none. Rows carry a source column, `-` when none was recorded |
| `foundry queue show <id>` | Yes (or `--offline`) | Renders `GetWorkItem` as one item's full durable record; an absent optional prints no line at all, so a recorded `worktree_removed: false` reads `no` while an unrecorded one is silent. Then renders `ListWorkItemEvents`: the item's own `work_item_*` events from the durable event log, one line each, selected by exact payload `item_id` (never by trace or project) across every monthly file, oldest first; an item with none prints `(no events)` |
| `foundry queue reconcile [--prune-branches]` | Yes | `ReconcileWork`: run now and print this invocation’s digest; rejects `--offline`; failures surface as INTERNAL; `prune_branches` deletes contained orphan branches |
| `foundry queue open` | Yes (or `--offline`) | Stopped work only (`render/stopped.rs`). **Needs you**: the questions of `ListExecutiveInvestigations`, escalated initiatives, escalated campaigns with no executive decision under way, and items with `care.holder` `owner` and no question, each with a `next:` command. A question prints its options (id, label, recommended mark) and its `queue answer` command; `Nothing needs you.` when empty. **Foundry is on it**: items with holder `foundry` (one row per investigation) and campaigns being decided. **Kept**: `campaign cancel --now` work, only when there is some. Anything behind a listed question, campaign or initiative is not listed again. `--offline` and an older daemon give no `care`: a neutral **Stopped** heading with the raw rows. When the questions cannot be read, **Needs you** says so. Escalations are campaign state, never ledger items |
| `foundry queue resume <id> [--origin <text>] [--after <id>]... [--not-before <when>]` | Yes | `ResumeWorkItem`: resume preserved work through a new task linked by exact `resumes` id, or an open `follow_up` through a new task from trunk that `continues` it, recorded `queued` for the scheduler; an unknown `--after` id or unparsable `--not-before` is INVALID_ARGUMENT; rejects `--offline` |
| `foundry queue answer <id> [--option <option-id>] [--text <words>]` | Yes | `ReplyExecutiveInvestigation` to the question the record asks now: `attention_at` is its latest update. `request_id` is `foundry_sdk::executive::answer_key` over the id, that time, the option and the words, so running the command again records nothing new and says `Already answered`. A question that changed in between refuses the reply. An unknown id or option is refused before anything is sent; rejects `--offline` |
| `foundry queue close <id> --reason <text> [--origin <text>]` | Yes | `CloseWorkItem`: settle preserved/needs_decision/failed cancelled; nonblank reason; retains prior evidence and disposition; Dispose Cancelled Work then removes unheld refs and worktree; rejects `--offline` |
| `foundry queue cancel <id> [--origin <text>]` | Yes | `CancelWorkItem`: settle submitted/queued/held cancelled with `cancelled by operator`; rejects `--offline` |
| `foundry queue hold <id> [--origin <text>]` | Yes | `HoldWorkItem`: queued → held, reason `held by operator`; emits `work_item_held`; rejects `--offline` |
| `foundry queue release <id> [--origin <text>]` | Yes | `ReleaseWorkItem`: held or dependency-blocked needs_decision → queued; refuses a `follow_up` and any item holding no root; drops settled dependencies; reason is the scheduler's verdict; emits `work_item_released`; rejects `--offline` |
| `foundry pacing show` | Yes (or `--offline`) | Renders `GetPacing`; `--offline` reads the ledger and both pacing files through `foundry_sdk::pacing::snapshot`, the same selection and order |
| `foundry pacing pause\|resume [--lane …]` | Yes | `PausePacing`/`ResumePacing`: persist the lane set to `FOUNDRY_PACING_STATE_PATH` by atomic rename, then emit `pacing_paused`/`pacing_resumed` for project `system`; rejects `--offline` |
| `foundry pacing drain [--timeout <duration>]` | Yes | `PausePacing` on every lane, then watch `work_item_settled` until no running item remains; on timeout re-reads `GetPacing` and exits 1 naming what still runs; does not resume lanes; rejects `--offline` |

All three take `--json`. The list forms emit an object with the arrays `items`,
`escalated_campaigns`, `escalated_initiatives` and `decisions` (the executive
records in `needs_attention`; `decisions_unavailable` says why it is empty when
nobody could say). A stopped item has `care`. `show` emits an object (the record's keys unchanged, plus an `events`
array), optional fields are absent when unset, and the human and JSON forms of
one command render from the same fetched data.

> **Note for scripts/automation**: without `--offline`, online `foundry queue`,
> `queue show` and `queue open` do not silently fall back and surface stable
> typed gRPC status errors instead. They render the daemon response directly,
> never read the client-side ledger or events files, and if
> `FOUNDRY_WORK_ITEMS_PATH` or `FOUNDRY_EVENTS_DIR` is absent the online path
> leaves it absent. If `foundryd` is not listening, all
> three fail with an error naming the matching `--offline` command and leave any
> existing client-side ledger file untouched byte-for-byte. A `NOT_FOUND` from
> `GetWorkItem` surfaces as the id-not-found error, not as an empty record.
> `--offline` reads `FOUNDRY_WORK_ITEMS_PATH` through
> `foundry_sdk::work_item::WorkItemStore::load` and applies the same grouping
> order the RPC documents: a missing or empty store renders empty groups and
> exits zero without creating the file, and a malformed one is an error.
> `queue show --offline` also reads `FOUNDRY_EVENTS_DIR` through
> `foundry_sdk::work_item_events::read_work_item_events`, the same selection
> and order `ListWorkItemEvents` applies: a missing events directory is
> `(no events)`, a fault reading the log is an error, and a malformed or glued
> log line is skipped with a warning without hiding the item's other events.

Owner controls record the CLI hostname and optional origin in `operator_action`,
without replacing submission origin. They select exact ids, share
`ledger_write_gate`, reload and atomically save before recording
`work_item_cancelled` on Watch and in the event log. Unknown ids are NOT_FOUND,
invalid input INVALID_ARGUMENT, and other states FAILED_PRECONDITION. They
never dispatch, abort running workflows or dispose of preserved work. A failed
save emits no cancellation, and earlier event history remains untouched.

Owner-directed preserved-work continuation uses `foundry queue resume <id>
[--origin <text>]`. It requires a live daemon and refuses `--offline`. Only a
`preserved` item with a usable preservation ref and a registered project can be
resumed. Foundry dispatches a new task with the original objective and starts
from the preserved local branch, remote ref or `bundle:<path>` through the
existing continuation path. When the preserved work does not contain current trunk, Foundry rebases it onto freshly fetched trunk before the agent starts (the preservation ref itself is not rewritten). If that rebase conflicts, the child is refused before any agent session: it settles `failed` with `land_blocked: continuation_conflict` and a reason that names the conflicting files, and the original stays `preserved`. The new record and its lifecycle payloads expose
`resumes`, the exact original id. Queue reads show this link in human and JSON
output. Submission identity and the parent's prior evidence remain intact;
the child records the hostname and optional origin in its `resume` operator
action.

The original obligation stays preserved until the linked task actually lands.
Then Foundry records its landing commit and appends `work_item_settled` for the
original and, transitively, for everything it resumed or continued. Failed, blocked, preserved and no-landing results leave it open.
An original cancelled by its owner stays cancelled even if its child lands.
Unknown ids return `NOT_FOUND`, blank inputs `INVALID_ARGUMENT`, ineligible
states or unusable evidence `FAILED_PRECONDITION`, and persistence failures
`INTERNAL`. A rejected admission dispatches no execution and invokes no agent.
An initial ledger-save failure creates no child or lifecycle events. Otherwise,
admission stages a `failed` child with reason `resume admission incomplete;
execution not dispatched`, no `started_at`, a `settled_at` and no disposition.
The child becomes `running` only after both admission lifecycle roots are
persisted and the final ledger save succeeds. Later failures leave that failed
child and preserve the parent and unrelated records. Successfully written roots
remain in history and on Watch even if a later admission step fails; failed
writes are never advertised on Watch. Earlier bytes, including partial appends,
are never truncated or rewritten.

A standalone task (no campaign context) that lands with verdict `remainder`
and at least one nonblank gap also opens a `follow_up` item in the same ledger
write (`FollowUp::from_landed_remainder`): `needs_decision`, never started, no
root, `follow_up { of, commit, obligation: remainder, gaps }`, objective = the
landed objective plus the gaps. One per landed item and obligation. The owner
discharges it with `queue resume` (a task from trunk with `continues` naming
it, so lineage settles it on landing) or `queue close`. The scheduler revives
a dependency-blocked `needs_decision` item (never started, still holding its
root) once every dependency is landed, waiting or running
(`pacing::revivable_dependents`), and announces `work_item_released`.

A good run closes the project's earlier failures. When `DurableWorkAdmission::complete`
settles a `project_run_started` item `landed`, it also settles the project's
`failed` maintenance items and `failed` `validation_requested` items that
settled before the run was submitted; a good validation closes only
validations; a dry run closes nothing (`WorkItemStore::settle_superseded_failures`).
A failing run records the advisory it left open in `WorkItem::unresolved_advisory`.
Such an item closes only when the closing run's last `release_tag_audited` has
`vulnerable: false` and no `scan_error`. An item with the reason `workflow
failed; inspect its trace` is judged from its stored process result, and counts
as an advisory failure when that result is gone.

Foundry, never the agent, watches trunk CI after landing. `SettleWorkItem`
records `ci: pending` (`foundry_sdk::trunk_ci::TrunkCiWatch`) on the run's own
item when it lands at a commit and its project has a registered GitHub `repo`;
lineage and supersession settlements are not watched, and nothing is
back-filled. The daemon's `TrunkCiWatcher` (`crates/foundryd/src/ci_watch.rs`,
injected clock and `TrunkCiGateway`; production uses `gh`) reads pending
watches under the ledger gate, asks GitHub outside it, and applies under it
again (`WorkItemStore::apply_trunk_ci`). `trunk_ci::conclude` is the whole
rule: red (`failure`, `timed_out`, `startup_failure`, `action_required`),
pending, green, `no_run` after `TRUNK_CI_GRACE` (15 min), `unavailable` after
`TRUNK_CI_LIMIT` (2 h). Red opens a `follow_up` with `obligation: trunk_ci`
in `failed`, holding failing jobs, the failed-log tail and the run URL; a later
green landing on the project settles it `landed`. So does a fix pushed from
anywhere else: the watcher asks for the newest runs of each branch with an open
trunk CI follow-up (`TrunkCiGateway::runs_on_branch`, at start and then at most
every 15 minutes per branch), `trunk_ci::recovered_at` decides, and
`WorkItemStore::settle_green_trunk_ci` settles. Every workflow that went red
must have passed in its newest completed run; a workflow that did not run on
the newer commit proves nothing. Each concluded watch emits
`trunk_ci_checked`. A campaign advance stands down before formation while any
watch on its project is pending (reason prefix `trunk_ci::AWAITING_TRUNK_CI`);
the watcher re-advances it once nothing on the project is pending. While a red
follow-up is open, `enforce_trunk_ci_truth` turns formation's `done` into a
fix `advance`, and `Campaign::complete` refuses with `TransitionError::TrunkCiRed`.
Tests drive `TrunkCiWatcher::tick` with `FakeTrunkCiGateway`; never real `gh`
or real time.

### Registry commands

Registry commands are daemon-authoritative in normal online use. `list`, `show`, `add`, `edit`, and `remove` go through `foundryd` via typed gRPC so reads and writes all observe the daemon-owned registry state. Pass `--offline` only for explicit recovery when the daemon is stopped and you intentionally need direct file access.

| Command | Daemon required? | Notes |
|---------|-----------------|-------|
| `foundry registry init` | No | Offline-only recovery command; requires `--offline`, creates an empty `~/.foundry/registry.json`, and never contacts `foundryd` |
| `foundry registry list` | Yes (or `--offline`) | Reads daemon-owned registry state via `RegistryList`; `--offline` reads the file directly |
| `foundry registry show <name>` | Yes (or `--offline`) | Reads daemon-owned registry state via `RegistryShow`; `--offline` reads the file directly |
| `foundry registry add …` | Yes (or `--offline`) | Adds via `RegistryAdd`; unreachable daemon is an error unless `--offline` is set |
| `foundry registry edit <name> …` | Yes (or `--offline`) | Edits via `RegistryEdit`; unreachable daemon is an error unless `--offline` is set |
| `foundry registry remove <name>` | Yes (or `--offline`) | Removes via `RegistryRemove`; unreachable daemon is an error unless `--offline` is set |

The gRPC RPCs are `RegistryList`, `RegistryShow`, `RegistryAdd`, `RegistryRemove`, and `RegistryEdit` (see `proto/foundry.proto`).

> **Note for scripts/automation**: `foundry registry init` is offline-only recovery and rejects runs without `--offline` before any daemon or filesystem mutation. Online `foundry registry list/show/add/edit/remove` commands do not silently fall back and surface stable typed gRPC status errors instead. `list` and `show` render the daemon response directly, never read the client-side registry file, and if `FOUNDRY_REGISTRY_PATH` is absent the online path leaves it absent. If `foundryd` is not listening, all five commands fail and leave any existing client-side registry file untouched byte-for-byte. Use `--offline` deliberately when you want direct file recovery semantics.
> Online `add`/`edit`/`remove` are also persistence-atomic: if the daemon cannot save the registry, the RPC returns `INTERNAL`, reports a stable `failed to persist registry state` message, and leaves the daemon-owned registry unchanged in memory and on disk.

### Sentinel commands

Sentinels are declarative, named, scheduled triggers that live inside `foundryd` and emit a configured event when their schedule fires. Five canonical sentinels ship in the default seed (see the Sentinel commands section below for full details).

The daemon auto-seeds `~/.foundry/sentinels.json` on first start and **additively merges** missing canonical seed entries on every restart, so new Foundry releases that add canonical sentinels reach existing installs automatically without manual JSON edits. User toggles, hand-edited cron, and user-added entries on the file are never overwritten. See `book/src/guide/sentinels.md` for the full model.

Five canonical sentinels ship in the default seed:

- `work-reconciler` (`30 */3 * * *`) — emits `WorkReconcileStarted` for `system`; reports inventory and conservatively settles preserved work. See `book/src/guide/work-reconciler.md`.
- `nightly-maintenance` (02:00 local) — emits `MaintenanceCycleStarted` for project `system`. Drives the maintenance run.
- `daily-commit-digest` (17:00 local) — emits `CommitDigestStarted` for project `system`. Drives the commit digest formation; output lands at `{FOUNDRY_DIGESTS_DIR}/{YYYY-MM-DD}.md`. See `book/src/guide/commit-digest.md`.
- `ops-digest` (every 3 hours, `0 */3 * * *`) — emits `OpsDigestStarted` for project `system`. Reads MBOS JSONL events, applies a pressure gate (≥25 new events or any anomaly), summarises via agent, and writes `{FOUNDRY_OPS_DIGESTS_DIR}/{YYYY-MM-DD}.md`. See `book/src/guide/ops-digest.md`.
- `nightly-supply-chain` (06:00 local, `0 6 * * *`) — emits `SupplyChainScanStarted` for project `system`. Scans every active project's working-tree lockfile for dependency advisories, classifies each against that repo's committed `.supply-chain-allow.json`, triages live findings by fix availability (auto-fixable vs policy-call), and writes a deterministic digest to `{FOUNDRY_SUPPLY_CHAIN_DIR}/{YYYY-MM-DD}.md`. Chain: `SupplyChainScanStarted → ScanSupplyChain → SupplyChainScanned → RemediateSupplyChain → SupplyChainRemediated → WriteSupplyChainDigest → SupplyChainScanCompleted`. Advisory — never fails a run. `RemediateSupplyChain` always classifies; its auto-fix engine (verified, commit-only Rust in-range bumps with gate-verify-and-rollback) is gated dark behind `FOUNDRY_SUPPLY_CHAIN_REMEDIATE` and inert by default. See `book/src/guide/supply-chain.md`.

| Command | Daemon required? | Notes |
|---------|-----------------|-------|
| `foundry sentinel list` | Yes (or `--offline`) | Reads daemon-owned sentinel state via `SentinelList`; `--offline` reads the file directly |
| `foundry sentinel show <name>` | Yes (or `--offline`) | Reads daemon-owned sentinel state via `SentinelShow`; `--offline` reads the file directly |
| `foundry sentinel enable <name>` | Yes (or `--offline`) | Enables via `SentinelEnable`; unreachable daemon is an error unless `--offline` is set |
| `foundry sentinel disable <name>` | Yes (or `--offline`) | Disables via `SentinelDisable`; unreachable daemon is an error unless `--offline` is set |

The gRPC RPCs are `SentinelList`, `SentinelShow`, `SentinelEnable`, and `SentinelDisable`. Successful `enable`/`disable` calls wake the daemon's in-process scheduler via a `Notify` so the next firing is recomputed immediately. Adding non-canonical (machine-local) sentinels still means hand-editing `~/.foundry/sentinels.json` and restarting `foundryd` — `foundry sentinel add | remove | edit` is deferred to a later slice.

> **Note for scripts/automation**: without `--offline`, online `foundry sentinel list/show/enable/disable` commands do not silently fall back and surface stable typed gRPC status errors instead. `list` and `show` render the daemon response directly, never read the client-side sentinel file, and if `FOUNDRY_SENTINELS_PATH` is absent the online path leaves it absent. If `foundryd` is not listening, all four commands fail and leave any existing client-side sentinel file untouched byte-for-byte. Online `enable`/`disable` are also persistence-atomic: if the daemon cannot save the sentinel store, the RPC returns `INTERNAL`, leaves daemon memory, scheduler-visible `list`/`show` state, scheduler notification state, and on-disk bytes unchanged, and the save path never falls back to direct destination writes or truncation.

## Payload Conventions

Task blocks in `foundryd` use typed `*Payload` structs from `foundry_sdk::payload` rather than untyped `serde_json` access.

**Reading a trigger payload:**

```rust
let p = trigger.parse_payload::<PreflightCompletedPayload>()?;
let all_passed = p.all_passed;
```

Use `.ok()` when parsing is best-effort (e.g., a block that sinks on multiple event types):

```rust
let strategic = trigger.parse_payload::<ProjectIterationRequestedPayload>().ok().and_then(|p| p.strategic).unwrap_or(false);
```

**Writing an output payload:**

```rust
let event_payload = Event::serialize_payload(&MyPayload { ... })?;
Event::new(EventType::SomethingCompleted, project, throttle, event_payload)
```

Or use the convenience method when deriving from the trigger event:

```rust
trigger.with_payload(EventType::SomethingCompleted, &MyPayload { ... })?
```

**Rules:**

- Do NOT invent new `*Payload` structs without a clear typed consumer — if you only need one or two fields, use direct `.get().and_then().unwrap_or()` Value access.
- Do NOT use `PayloadExt` (`.str_or`, `.bool_or`, etc.) or `Event::payload_str_or` etc. in task block production code. Those helpers are reserved for `foundry-cli` display logic.
- Wire format must remain byte-for-byte identical — typed structs serialize to the same JSON shape as the untyped `json!({})` they replace.
- `dry_run_events` serialization failures must use `.expect("... is infallibly serializable")`, not `.unwrap_or_else(|_| json!({}))`.

## Tracing

Foundry uses OpenTelemetry-shaped nested spans. Every event carries `trace_id` (32-char hex), `span_id` (16-char hex), and `parent_span_id` (16-char hex). It also carries `causation_id` — the `id` of the event that triggered the block which emitted it — recording the domain causality edge independent of span structure (`None` for root events), and `gather_id` — the fan-out (scatter/gather) group the event belongs to (`None` outside any fan-out). The engine stamps span fields per two rules (default + span-opener registry), stamps `causation_id` unconditionally, and propagates `gather_id` verbatim like `trace_id`; all stamping is "set if unset". Subprocesses inherit `TRACEPARENT`.

See `book/src/architecture/tracing.md` for the full model. `EventType::is_span_opener` is an exhaustive `match` with no wildcard arm — adding a new `EventType` variant will not compile until it is classified (opener or non-opener) in that function. The compiler prompts the decision; no separate manual step is required.

## Key Conventions

- Edition 2024, Rust 1.101+, `unsafe_code` is denied
- Clippy pedantic warnings enabled with selective exceptions (see any crate's `Cargo.toml`), including `unwrap_used` and `expect_used` at `warn` in `[workspace.lints.clippy]` — see the Failure Policy section above
- gRPC via tonic/prost, proto definition in `proto/foundry.proto`
- Both `foundryd` and `foundry-cli` compile the proto in their `build.rs`
- Structured logging via `tracing` with `info_span!` for request correlation
- No external observability dependencies — tracing spans only
- All tasks must include tests and all relevant documentation updates

## Failure Policy

Failures must be surfaced explicitly and handled by a single consistent policy —
never silently discarded, defaulted into false success, or escalated to a panic
in long-lived state. Every fault (an `Err`, a poisoned lock, a failed spawn, a
malformed line) must be routed through exactly one of three permitted
dispositions:

- **Propagate** — return `Err`/`Result`. The default for anything a caller can
  act on.
- **Record** — convert the fault into a typed field in the emitted payload
  (e.g. `scan_error`, `error`) so a downstream consumer sees it. Required when
  an advisory formation must not fail the workflow but also must not report a
  non-result as a clean result.
- **Absorb** — discard the fault only with both (a) a `// Best-effort:`
  comment naming why the failure is irrelevant to the caller, and (b) a
  `tracing::warn!` (or `error!`/`debug!` where the policy calls for a
  different level) carrying the error. `let _ = <fallible call>` with neither
  marker is prohibited. Exempt: `let _ = writeln!(out, ...)` / `write!` calls
  into an owned `String` in `crates/foundry-cli/src/render/*`, since
  `fmt::Write` into a `String` is infallible and carries no fault to surface.

Panicking (`unwrap`/`expect`) is permitted only for genuinely infallible
operations, and must carry `#[allow(clippy::expect_used, reason = "...")]`
naming the invariant that makes it infallible. It is never acceptable for lock
poisoning in `foundryd`, because `foundryd` is long-lived state — a poisoned
lock must not be allowed to take down the daemon process; it must be recovered
or converted into a typed error/status response instead.

## Dispatch / Routing

The engine is the single routing authority. Blocks are matched by two sequential filters before `execute()` is called:

1. **`sinks_on()`** — coarse event-type filter (which `EventType` values this block handles)
2. **`accepts(&self, trigger: &Event) -> bool`** — fine-grained payload-level predicate

### accepts() convention

Move a guard into `accepts()` when it says **"this event isn't for me"** based on payload content:

- Payload flag or field that determines whether the block should run (e.g. `strategic: true`, `all_passed: true`, `vulnerable: true`)
- Workflow-type routing (e.g. "only handle `Validate` workflow preflight events")
- Result-state routing (e.g. "only handle passing pipeline checks" → `decides_passing`)

`accepts()` should **always** handle payload parse errors by returning `false` (unknown events are rejected, not panicked on).

The default implementation returns `true`, so blocks with no payload filter do not need to override it.

### Leave in execute()

Two distinct kinds of guard belong in `execute()` rather than `accepts()`. Use the appropriate comment to distinguish them:

**`// Domain skip:`** — the guard emits a meaningful domain event that downstream blocks consume. Must stay in `execute()` because `accepts()` cannot emit events. Examples:

- `OpsDigestCompleted { skipped: true }` — tells the write block to short-circuit
- `ProjectValidationCompleted { status: "skipped" }` — domain fact that validation was skipped
- `PreflightCompleted { skipped: true }` — maintenance-workflow preflight bypass; downstream plan block reads this
- `ProjectRunCompleted { success: false }` — cycle-gather terminal emitted when validation fails

**`// Defensive:`** — the guard is unreachable in production because an `accepts()` predicate already filters the event, but is kept as a safety net. Does **not** emit a domain event. Example:

```rust
let CommitDecision::Proceed { cve } = decide_commit(trigger) else {
    // Defensive: accepts() filters SkipNestedLoop and SkipNoChanges before dispatch.
    return skip!("Skipped: no commit needed");
};
```

A future code audit must not re-flag `// Defensive:` guards as missing `// Domain skip:` comments — they are intentionally different.

The "project not in registry" case (via `require_project!`) returns `TaskBlockResult::project_not_found` — a block-level failure, not a domain event — so it also stays in `execute()` but carries neither comment. See the `require_project!` macro doc for the rationale.

The test naming convention reflects this split:

- `accepts_returns_false_when_*` / `accepts_returns_true_when_*` — sync unit tests for the `accepts()` predicate
- `dry_run_and_accepts_agree_on_skip_for_*` — verifies that `dry_run_events` and `accepts()` agree, and also verifies the `simulate()` mirror (replaces old `dry_run_and_execute_agree_on_skip_for_*`)
- Domain-skip tests remain async and test `execute()` behavior directly

### Dry-run simulation convention

Mutator blocks implement `SimulatedSuccess` (from `foundry-blocks::blocks::dry_run`) and use `dry_run_via_simulation!()` to generate `dry_run_events`. Hand-written `dry_run_events` overrides are prohibited.

- `simulate(&self, trigger)` — produces a synthetic success outcome from the trigger (no I/O). Returns `Option<T>` where `None` means skip (same condition as `accepts()`).
- `success_events(&self, trigger, outcome)` — SINGLE source of truth for event construction; called by the generated `dry_run_events`.
- Skip conditions live in `accepts()` (routing) and are mirrored in `simulate()`'s `Option<T>` return; the `dry_run_and_accepts_agree_on_skip_for_*` tests are regression guards over this structural invariant.

This is now universal — every Mutator block in the workspace composes via `TaskBlock` + `SimulatedSuccess` + `dry_run_via_simulation!()`. There is no second composition mechanism.

## Branching Workflow

This project follows trunk-based development. `main` is the only long-lived branch. All work lands on `main` via direct commit. Feature branches are not pushed to `origin` and pull requests are not used. Short-lived local working branches (e.g. from hopper worktrees) are merged to `main` and deleted locally before work is considered complete.

## CI / Release

- **CI** runs on push/PR to `main`: fmt, clippy, test, doc, deny (`.github/workflows/ci.yml`)
- **Integration** runs the ignored tests every night and on demand (`.github/workflows/integration.yml`)
- **Release** runs on tag push (`v*`): builds macOS arm64, macOS x86_64, and Linux x86_64 binaries, creates a GitHub release with tarballs and checksums (`.github/workflows/release.yml`)

**Do NOT use `foundry release foundry`.** The foundry release-chain workflow hangs silently when applied to foundry itself, because `foundryd` cannot replace the running `foundryd` binary mid-release. All other registered projects release via `foundry release <project>` normally; foundry itself must be released manually.

To cut a release:

```bash
# 1. Update version in Cargo.toml [workspace.package] and (as convention) skill/foundry/SKILL.md
#    metadata.version (see "Deployable Skill" below — runtime no longer stamps this, but keep
#    it in sync for human readers).
# 2. Update CHANGELOG.md — move [Unreleased] content to a new dated [vX.Y.Z] section.
# 3. cargo build to refresh Cargo.lock.
# 4. Commit the bump, then:
git tag v0.X.Y
git push origin main --tags

# 5. Build, validate, and deploy locally from this source revision while the
#    Release workflow publishes distribution tarballs. Do not wait for GitHub
#    publication before deploying a locally validated build.
# 6. Swap the running daemon onto the new binary. Use ./install.sh — it does
#    `cargo install --locked` for both binary crates AND re-signs them on macOS with
#    stable code-signing identifiers. Do NOT run a bare `cargo install`:
#    cargo's ad-hoc signature is hash-derived and changes every rebuild, so
#    macOS TCC sees a brand-new app and re-prompts (or silently denies) the
#    daemon's privacy grants. (`foundry`'s registry install_command is null —
#    install.sh is the canonical installer.)
./install.sh
# then reload the daemon so the running process picks up the new, stable-signed binary:
launchctl unload ~/Library/LaunchAgents/com.mojility.foundryd.plist
launchctl load   ~/Library/LaunchAgents/com.mojility.foundryd.plist
```

#### On the Linux ops host (`mojility-ops-01`)

Build the Linux release on the host itself, from the tag, and install the
binaries it produced. The script builds with the toolchain the tag pins in
`rust-toolchain.toml`, the same one release CI uses. It puts rustup's proxies
in `~/.cargo/bin` first on `PATH` and clears any inherited `RUSTUP_TOOLCHAIN`,
because a non-interactive ssh shell may lack `~/.cargo/bin` and mise's cargo
shim ignores both the override and the toolchain file. It installs the pinned
toolchain if needed and stops if `rustc` reports a different version.
GitHub publication runs in parallel and does not gate this deployment:

```bash
cd ~/Work/Projects/Mojility/foundry && git pull --ff-only
scripts/build-linux-release.sh v0.X.Y
# pinned toolchain, gates, release build, tarball; prints the SHA-256
foundry pacing drain --timeout 30m      # holds every lane, waits for running work to settle, exits 0 when idle; never during the 02:00 nightly
tar -C /tmp/f -xzf ~/.cache/foundry-release/foundry-0.X.Y-linux-x64.tar.gz
sudo install -m 0755 /tmp/f/foundry /tmp/f/foundryd /usr/local/bin/
systemctl --user restart foundryd
foundry pacing resume --lane all        # the drain's pause survives the restart; lift it
foundry init --global --force           # the skill is bundled in the binary; install the new one for every agent on this host
which foundry && foundry --version && foundry status && foundry sentinel list
```

When a promotion includes craftsperson guidance changes, refresh the host's
installed agent copies from the `guidelines` source too.
Inspect `cmx agent list --json` for installed agents and their platforms.
Check each copy for local changes with
`cmx --platform <platform> agent info <name> --json`.
Refresh the source with `cmx source update guidelines`.

Do not overwrite local changes silently.
Update each installed craftsperson copy with
`cmx --platform <platform> agent update <name>`.
Use `cmx doctor --all --json` to check the resulting copies.
New agent sessions receive the installed guidance.

The script builds in a detached worktree with one target directory
(`~/.cache/foundry-release/target`) and deletes both when it exits, pass or
fail; only the tarball stays. Do not build releases anywhere else on the host:
release build output is tens of gigabytes, and leftover target directories
filled the root filesystem on 2026-09-25. The script gives gates temporary campaign,
ledger, worktree and preservation paths. Use the same path overrides for Linux
coverage runs so fixtures cannot wait on production campaign locks. Log the install in
`Automation/infrastructure/servers/mojility-ops-01.md` in the Operations repo.

Local build validation, installation, and daemon reload are required for the
fix to take effect. Verify GitHub publication separately before calling the
release complete. The reload must come after `install.sh`, so the live process
uses the stable signature. See `launchd/README.md` for the load/unload commands.

The repo is public under `svetzal/foundry`. Homebrew distribution via `svetzal/homebrew-tap` — the release workflow auto-updates the formula.

Install via Homebrew:

```bash
brew tap svetzal/tap
brew install foundry
```

## CLI Rendering Convention

`foundry-cli` follows a **functional core, imperative shell** pattern for all display output.

- **`crates/foundry-cli/src/render/`** is the pure functional core.  Every function takes data (proto types, SDK types, parsed payloads) and returns a `String`.  No `println!`, no I/O, no gRPC, no filesystem.  The `#![deny(clippy::print_stdout, clippy::print_stderr)]` lint in `render/mod.rs` enforces this.
- **Command modules** (`event_commands.rs`, `workflow_commands.rs`, etc.) are the imperative shell: they fetch data, call render functions, and call `print!` or `println!` exactly once per logical output.
- The exemplar is `render/trace_tree.rs` (moved from `trace_tree.rs`): `build_forest()` + `render(&[SpanNode], out: &mut String)` — pure, zero `println!`, with tests.

**Submodules:**

| Module | Renders |
|--------|---------|
| `render::workflow` | Watch event lines, scout results, validation results |
| `render::event` | Flat traces, history tables, live watch lines, workflow status |
| `render::registry` | Project detail and table views |
| `render::sentinel` | Sentinel detail and table views |
| `render::trace_tree` | OTel-shaped span tree (moved from top-level) |

**Adding new display output:** write a pure function in the appropriate render submodule, test it with unit tests, then call it from the command module with a single `print!("{}", render::...)`.

## Documentation

mdBook documentation lives in `book/`. Build with:

```bash
mdbook build book/
```

## Deployable Skill

The `skill/foundry/` directory contains the Claude Code skill that teaches agents how to use Foundry. It is deployed via `foundry init`:

- `foundry init` — installs to `~/.claude/skills/foundry/` (globally, the default)
- `foundry init --local` — installs to `.claude/skills/foundry/` (project scope)
- `foundry init --global` — accepted no-op alias; global is the default (load-bearing: foundry's registry derives `{binary} init --global --force` as the skill-install command)
- `foundry init --remove` — uninstalls the skill and cleans the lock entry in `~/.config/context-mixer/`

Installation is managed by [cmx-core](https://github.com/svetzal/context-mixer2/tree/main/cmx-core). Installed files are byte-identical to the bundled content; the installed version is tracked via a lockfile under `~/.config/context-mixer/cmx-lock.json` rather than stamped into the file content.

When adding new CLI commands or workflows, update the in-repo skill files (`SKILL.md`, `references/workflows.md`, `references/event-model.md`) to match, then re-run `foundry init` to deploy globally.

The `metadata.version` field in `skill/foundry/SKILL.md` should be kept in sync with the workspace version in `Cargo.toml` as an authoring convention for human readers, but the runtime no longer stamps or reads it — the cmx-core lockfile is the sole source of truth for the installed version.

## Key Directories

- `~/.foundry/registry.json` — project registry; online `list/show/add/edit/remove` route through `foundryd` gRPC so both reads and mutations use daemon-owned state. Use `--offline` only for direct file recovery while the daemon is not running.
- `~/.foundry/campaigns.json` holds durable campaigns, initiatives, findings
  and cycle state. `foundryd` owns online reads and mutations. Use direct
  file access only for explicit `--offline` recovery.
- `~/.foundry/initiatives/<name>/BRIEF.md` is the authoritative initiative brief.
- `~/.foundry/work-items.json` — one durable queue for all engineering workflows.
  Every root enters `queued` before blocks run, including raw emitted roots.
  The engine admission boundary shares the scheduler's ledger write gate.
  Submission and start lifecycle writes must succeed before dispatch.
  The complete persisted `started_root` proves execution ownership; a payload
  with `admitted_work_item_id` alone is insufficient.

  | Kind | Root | Completion |
  |------|------|------------|
  | `task`, `campaign_cycle`, `major_upgrade` | Task `ExecutionRequested` | Typed `TaskRunCompleted`, with slot retained through cleanup |
  | `maintenance` | `ProjectRunStarted`, `ProjectMaintenanceRequested` | Whole project traversal |
  | `release` | `ReleaseRequested` | Whole release, pipeline and installation traversal |
  | `remediation` | Vulnerability and pipeline roots | Whole remediation traversal |
  | `workflow` | Iteration, validation, campaign formation, summaries, scans, digests and other roots | Whole traversal |

  Downstream steps on an owned repository reuse the root's slot. Independent
  tasks and campaign advances queue before the parent releases its slot.
  The nightly stages every project before waiting for gathered results.
  Queued and held items survive restart. Recovery rejoins their maintenance
  gathers instead of closing them as interrupted. Cancellation emits a typed
  failed terminal. Items interrupted during execution settle `failed` with
  `daemon restarted`. Dry runs also queue because observers can run agents or checks. Mutator
  simulation remains active; successful dry-run records say
  `dry-run completed; mutations simulated`. Lightweight control queries,
  reconciliation and operator controls remain immediate.

  Source, trace, span and gather membership survive admission and dispatch.
  Typed task settlement retains supersession and preservation evidence.
  System digest and summary agents consume host capacity and share a system
  resource lock for their output files. They do not lock project repositories.
  Supply-chain auto-fix reserves all active project repositories for
  its sequential scan and aggregate digest. This can delay the whole scan;
  no busy project is omitted. Audit-only scans use a system slot.

  The `workflow` kind is new in 0.43. Older binaries cannot read its ledger
  records. Save the pre-upgrade ledger and events before promotion. After new
  work is admitted, prefer a forward fix. Do not roll back by deleting queued
  records or restoring an old ledger over new work.

- `~/.foundry/pacing.json` — operator-edited pacing limits: `{"max_running": 2}` (the host running cap). Missing means the defaults; malformed falls back to the defaults with a warning. Read on every scheduler tick and every `GetPacing`; never written by the daemon.
- `~/.foundry/pacing-state.json` — daemon-owned pause state: `{"version": 1, "paused": ["campaign"]}` in lane order. Written by `PausePacing`/`ResumePacing` through an atomic rename; in force after a restart. A malformed file fails closed: every lane is treated as paused until repaired. The scheduler (`foundryd::pacing::PacingScheduler`) ticks under the ledger write gate: it loads the ledger and both files, runs the pure rules in `foundry_sdk::pacing::evaluate` (dependency settled non-landed or unknown → `needs_decision` first; then repository busy → host at capacity → not before → waits on → lane paused → start; interactive lane first, then oldest submission; a `reservation_if_free` item waits only on its own repository and, at start, takes its reservation only if every reserved repository is free, else `StartWithoutReservation` and the scheduler clears `reserved_projects`), saves the ledger once, then announces `work_item_started`/`work_item_settled` and dispatches each started root through `spawn_workflow`. It wakes on every `work_item_*`/`pacing_*` broadcast event, on the resume-admission wake handle, at the earliest `not_before`, and every 15 s. Admission is `DurableWorkAdmission` at the engine routing boundary and `admit_resume` for preserved task continuations. The scheduler retains each exact started root as durable ownership proof. It starts the original event type on the same source, trace and gather. `CheckCharter` also requires the marker for task roots.
- `~/.foundry/worktrees/` — disposable isolated worktrees used by one-shot task executions
- `~/.foundry/preserved/` — fallback Git bundles when a non-complete task branch cannot be pushed to its remote
- `~/.foundry/evidence/<trace>/<attempt>/` — each agent run's scratch directory (`proof.json`, `blocker.json`, `logs/`), exported to the agent as `FOUNDRY_SCRATCH_DIR`. Agents never write scratch into the project checkout, and no Foundry commit stages a path under `.foundry/`. Finalize Task removes build output and files over 64 MiB from a task's scratch directory and lists them in `trimmed.json`. Pruned by the daemon after `FOUNDRY_EVIDENCE_RETENTION_DAYS`. `~/.foundry/evidence/gate-logs/` holds failed-gate logs under the gate runner's own 14-day / 1 GiB policy.
- `~/.foundry/sentinels.json` — sentinel store; auto-seeded by the daemon on first start with the canonical entries (`nightly-maintenance`, `daily-commit-digest`, `ops-digest`) and additively merged with the canonical seed on every restart. Mutations (`enable`/`disable`) go through `foundryd` gRPC so the in-memory scheduler is kept in sync (use `--offline` to write the file directly when the daemon is not running)
- `~/.foundry/traces/YYYY-MM-DD/` — persistent trace files (survive daemon restarts)
- `~/.foundry/audits/{project}/` — centralized audit logs
- `~/.foundry/digests/YYYY-MM-DD.md` — daily commit digest output, one file per day. Override the parent dir via `FOUNDRY_DIGESTS_DIR`; Stacey's setup points it at `~/Work/Operations/Automation/commit-digests` via the launchd plist.
- `~/.foundry/ops-digests/YYYY-MM-DD.md` — ops digest output (periodic summary of MBOS events), one file per day. Override the parent dir via `FOUNDRY_OPS_DIGESTS_DIR`.
- `~/.foundry/ops-digest.watermark` — ISO 8601 timestamp of the newest MBOS event included in the last successfully written ops digest. Advances atomically after each write so subsequent runs only process newer events.
- `~/.foundry/triage/YYYY-MM-DD.md` — post-maintenance failure triage digest, one file per maintenance run. Override the parent dir via `FOUNDRY_TRIAGE_DIR`. See `book/src/guide/maintenance-triage.md`.
- `.dependency-holds.json` (per repo, committed) — dependency holds: keep a package at or below a version until an expiry. Foundry reads it, never writes it; it mirrors `.supply-chain-allow.json`. See `book/src/guide/dependency-update-policy.md`.
- `~/.foundry/supply-chain/YYYY-MM-DD.md` — nightly supply-chain advisory scan digest, one file per scan. Override the parent dir via `FOUNDRY_SUPPLY_CHAIN_DIR`. See `book/src/guide/supply-chain.md`. The per-repo allowlist `.supply-chain-allow.json` is a neutral artifact Foundry reads (never writes).
- `~/.foundry/events/YYYY-MM.jsonl` — event persistence (configurable via `FOUNDRY_EVENTS_DIR`)

## Future Direction: Agent Efficacy Retrospectives

Foundry already captures rich event data about agent activity — iterations, maintenance runs, gate results, failures, retries. The next step is automated retrospectives on agent efficacy: analyzing patterns across runs to surface what's working, what's failing persistently, and where agent time is being wasted. This could feed back into the MBOS event stream as `ai_learning_detected` events, closing the loop between automated work and operational awareness. See the archived `Skills/_archived/LearningReview/` in Operations for the original concept.

## Environment Variables

Every `~/.foundry` default below is under `FOUNDRY_HOME` when that is set.

| Variable | Default | Purpose |
|----------|---------|---------|
| `FOUNDRY_HOME` | `~/.foundry` | The whole Foundry home. Every default path below, and those with no variable of their own (evidence, agent sessions, tool logs, sandboxes, the ops-digest watermark), moves with it. A per-path variable still wins. An empty value counts as unset. Set it for the daemon **and** for the operator's shell, so offline CLI commands read the same files. |
| `FOUNDRYD_LOCK_PATH` | `~/.foundry/foundryd.lock` | `foundryd` single-instance lock file (holds the running daemon's pid) |
| `FOUNDRY_REGISTRY_PATH` | `~/.foundry/registry.json` | Project registry file |
| `FOUNDRY_CAMPAIGNS_PATH` | `~/.foundry/campaigns.json` | Durable campaign store |
| `FOUNDRY_WORKTREES_DIR` | `~/.foundry/worktrees` | Isolated task worktrees |
| `FOUNDRY_PRESERVED_DIR` | `~/.foundry/preserved` | Fallback preserved-work bundles |
| `FOUNDRY_SENTINELS_PATH` | `~/.foundry/sentinels.json` | Sentinel store file |
| `FOUNDRY_RECONCILE_DIR` | `~/.foundry/reconcile` | Daily work-reconciliation report directory; reporting is not authoritative state |
| `FOUNDRY_WORK_ITEMS_PATH` | `~/.foundry/work-items.json` | Durable work-item ledger |
| `FOUNDRY_PACING_PATH` | `~/.foundry/pacing.json` | Operator-edited pacing limits (`max_running`) |
| `FOUNDRY_PACING_STATE_PATH` | `~/.foundry/pacing-state.json` | Daemon-owned paused-lane state |
| `FOUNDRY_EVENTS_DIR` | `~/.foundry/events` | JSONL event output directory |
| `FOUNDRY_TRACES_DIR` | `~/.foundry/traces` | Persistent trace storage |
| `FOUNDRY_AUDITS_DIR` | `~/.foundry/audits` | Centralized audit logs |
| `FOUNDRY_DIGESTS_DIR` | `~/.foundry/digests` | Daily commit-digest output directory |
| `FOUNDRY_OPS_DIGESTS_DIR` | `~/.foundry/ops-digests` | Ops-digest output directory |
| `FOUNDRY_OPS_EVENTS_DIR` | `~/Work/Operations/Events/intake` | MBOS JSONL intake directory |
| `FOUNDRY_TRIAGE_DIR` | `~/.foundry/triage` | Post-maintenance triage digest output directory |
| `FOUNDRY_SUPPLY_CHAIN_DIR` | `~/.foundry/supply-chain` | Nightly supply-chain advisory digest output directory |
| `FOUNDRY_GATE_TIMEOUT_SCALE` | `1.0` | Multiplies every gate timeout on this host (a gate's own `timeout` and the 10-minute default), and so the Finalize Task git-hook limit derived from the required gates (5 minutes to 2 hours). Set on slower hosts so gate files stay calibrated to the fastest machine; ops-01 sets `2.0` in `~/.config/foundry/foundryd.env`. |
| `FOUNDRY_MIN_FREE_DISK_GB` | `15` | A filesystem is low when its free space is under this many GB **and** under `FOUNDRY_MIN_FREE_DISK_PERCENT`. Tasks and maintenance refuse to start on a low filesystem ("insufficient disk"); the summary and the ops digest report it. `0` turns the check off. |
| `FOUNDRY_MIN_FREE_DISK_PERCENT` | `10` | The percentage half of the low-disk test above. |
| `FOUNDRY_SCRATCH_DIR` | set per run | Foundry sets it for each agent session to that run's scratch directory (`~/.foundry/evidence/<trace>/<attempt>/`). `foundry capture` writes logs to its `logs/` directory when no `--log-dir` is given. Do not set it yourself. |
| `FOUNDRY_ORPHAN_SWEEP_DAYS` | `7` | Each work reconcile run removes Foundry worktrees and `foundry-task/*` branches (local, origin, stale tracking refs) that no open or waiting item owns or starts from and that nothing changed for this many days. No trunk proof. Skipped in a run that cannot account for a running item. Unparseable means the default; `0` turns the sweep off. |
| `FOUNDRY_EVIDENCE_RETENTION_DAYS` | `30` | `foundryd` deletes evidence trace directories (`~/.foundry/evidence/<trace>/`) with no write for this many days, at start-up and every 6 hours. It never deletes `evidence/gate-logs/` (own policy: 14 days, 1 GiB) or a trace that ledger work still holds (queued, held, running, cleanup unfinished), and deletes nothing when the ledger is unreadable. Unparseable means the default; `0` turns pruning off. |
| `FOUNDRY_GRPC_MAX_MESSAGE_MIB` | `64` | Largest gRPC message, in MiB, that `foundryd` and the `foundry` CLI send or accept (tonic's own default is 4 MiB). A whole-ledger `ListWorkItems` grows with the ledger. Set the same value on the daemon and the CLI host. Unparseable or `0` means the default. |
| `FOUNDRY_MAJOR_TASKS_PER_PROJECT` | `2` | Most major-upgrade tasks the nightly majors lane dispatches for one project. Overflow is reported in the summary with its `foundry task` command. |
| `FOUNDRY_MAJOR_TASKS_PER_NIGHT` | `6` | Most major-upgrade tasks the nightly majors lane dispatches across every project. |
| `FOUNDRY_SUPPLY_CHAIN_REMEDIATE` | *(unset → off)* | Truthy (`1`/`true`/`yes`/`on`) enables the supply-chain auto-fix engine (verified, commit-only Rust in-range bumps). Off by default — the formation only classifies until this is set. |

The canonical `work-reconciler` sentinel runs at `30 */3 * * *`, emitting
`work_reconcile_started` for system and paired `work_reconcile_completed`.
It shares conservative Git supersession proof and `ledger_write_gate`, retains
preservation evidence and performs guarded cleanup only for landed items. After a successful origin
fetch, supersession can be proved against either the local registered trunk or
`refs/remotes/origin/<branch>`; findings name the proving trunk and report when
the two commits differ. Failed fetches or absent origin retain existing behaviour.
Orphan, broken, unresolved and error findings reach the real ops observation
anomaly path. A running item with no recorded worktree is unresolved only when
its kind runs in one (`WorkItemKind::is_task_shaped`); maintenance, releases,
remediations and workflows use the registered checkout. Either way the sweep
stands down while it runs. See
`book/src/guide/work-reconciler.md`. `queue reconcile` requires the daemon;
inspection, fetch, ledger and digest-write failures surface as gRPC INTERNAL.

When a work item settles, Foundry disposes of what it no longer needs. A
landed item loses its worktree and its `foundry-task/*` branches, locally and
on origin; each branch needs fresh proof that the registered trunk contains it.
A cancelled item (`queue cancel`, `queue close`, a campaign carry or
cancellation), and an item a later landing superseded through `resumes` or
`continues`, loses the same things with no trunk proof. A preserved, open or
waiting item keeps everything. A ref that another open or waiting item owns or
starts from (`base_ref`) is kept until that item settles, then it goes. Only
`refs/heads/foundry-task/*` branches and worktrees under the Foundry worktrees
root are touched. Deletion refuses a branch a worktree has checked out and uses
a lease on the observed commit; the origin deletion pushes with `--no-verify`.
Ownership compares exact refs across every registered project sharing the
repository. Disposal never fails a settlement: a missing origin or an auth
failure is a warning, recorded on the item as what was left. A landing records
the outcome on `work_item_settled`; a cancellation, or a ref a later settlement
released, gets `work_item_disposed` (Dispose Cancelled Work block), and
`foundry queue show` prints it on a second line. Disposal decides under the
ledger write gate, releases it for Git, then reloads under the gate to record;
a concurrent state or ref change wins over the stale result. The reconciler
sweeps aged orphans that disposal missed (see Work reconciliation).
