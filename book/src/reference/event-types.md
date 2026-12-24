# Event Types

All event types are defined in `foundry-sdk/src/event.rs` as the `EventType`
enum. The string representation uses `snake_case`.

Every event carries these common fields:

| Field            | Type               | Description                                       |
| ---------------- | ------------------ | ------------------------------------------------- |
| `id`             | string             | Deterministic SHA-256 derived ID, prefixed `evt_` |
| `event_type`     | string             | Snake-case event type name                        |
| `project`        | string             | Project this event relates to                     |
| `occurred_at`    | RFC 3339 timestamp | When the event happened                           |
| `recorded_at`    | RFC 3339 timestamp | When the event was logged                         |
| `throttle`       | string             | `full` or `dry_run`                               |
| `payload`        | JSON object        | Event-type-specific fields (see below)            |
| `trace_id`       | string or null     | OTel trace identity                               |
| `span_id`        | string or null     | Current workflow span identity                    |
| `parent_span_id` | string or null     | Parent span identity                              |
| `causation_id`   | string or null     | Event that caused this event                      |
| `gather_id`      | string or null     | Scatter/gather group identity                     |

## Hello-World (engine validation)

| Type                 | Description                               |
| -------------------- | ----------------------------------------- |
| `greet_requested`    | Request to compose and deliver a greeting |
| `greeting_composed`  | Greeting message has been composed        |
| `greeting_delivered` | Greeting has been delivered (side effect) |

**`greet_requested` payload**

| Field  | Type   | Description   |
| ------ | ------ | ------------- |
| `name` | string | Name to greet |

**`greeting_composed` payload**

| Field      | Type   | Description            |
| ---------- | ------ | ---------------------- |
| `greeting` | string | Composed greeting text |

## Vulnerability Remediation

| Type                     | Description                                         |
| ------------------------ | --------------------------------------------------- |
| `scan_requested`         | Request to scan a project for known vulnerabilities |
| `vulnerability_detected` | A vulnerability was found (or injected externally)  |
| `release_tag_audited`    | Latest release tag scanned for the vulnerability    |
| `main_branch_audited`    | Main branch checked for the same vulnerability      |
| `remediation_started`    | Automated fix attempt initiated                     |
| `remediation_completed`  | Fix attempt finished (success or failure)           |

**`vulnerability_detected` payload**

| Field        | Type            | Description                                              |
| ------------ | --------------- | -------------------------------------------------------- |
| `cve`        | string          | CVE or advisory ID (e.g. `"CVE-2026-1234"`)              |
| `vulnerable` | bool            | Whether the project is affected                          |
| `dirty`      | bool (optional) | Whether the main branch still contains the vulnerability |

**`release_tag_audited` payload**

| Field        | Type            | Description                                                |
| ------------ | --------------- | ---------------------------------------------------------- |
| `cve`        | string          | CVE from the scan or forwarded from the trigger            |
| `vulnerable` | bool            | Whether the release tag is affected                        |
| `dirty`      | bool (optional) | Forwarded from the upstream trigger for downstream routing |

**`main_branch_audited` payload**

| Field   | Type   | Description                                          |
| ------- | ------ | ---------------------------------------------------- |
| `cve`   | string | CVE identifier                                       |
| `dirty` | bool   | `true` if the vulnerability is still present on main |

**`remediation_completed` payload**

| Field     | Type   | Description                              |
| --------- | ------ | ---------------------------------------- |
| `cve`     | string | CVE that was remediated                  |
| `success` | bool   | Whether the fix was applied successfully |

## Release Lifecycle

| Type                         | Description                                    |
| ---------------------------- | ---------------------------------------------- |
| `release_requested`          | Decision made to cut a patch release           |
| `release_completed`          | Release tag created and pushed                 |
| `release_pipeline_completed` | GitHub Actions build/publish workflow finished |

**`release_completed` payload**

| Field     | Type           | Description                                 |
| --------- | -------------- | ------------------------------------------- |
| `cve`     | string         | CVE that prompted the release               |
| `release` | string         | Release type (e.g. `"patch"`)               |
| `new_tag` | string or null | Semver tag extracted from Claude CLI output |
| `success` | bool           | Whether the Claude CLI invocation succeeded |
| `left_uncommitted` | string array (optional) | Files a failed release left uncommitted in the registered checkout that were clean when it started, relative to the repository root. Absent on success and when it left none |
| `sync_failure` | string (optional) | Why the registered checkout could not be brought level with `origin/<branch>` before the release: `"dirty_tree"`, `"diverged"`, `"wrong_branch"` or `"remote_unavailable"`. When present the agent never ran |
| `fast_forwarded` | int (optional) | Commits fast-forwarded from `origin/<branch>` before the agent ran (`0` when the checkout was already level). Absent when the sync was refused or the checkout is not a git work tree |

Before the agent is asked to bump anything, the release fetches and
fast-forwards the registered checkout to `origin/<branch>`, where `<branch>`
is the project's registered branch. A dirty tree, a diverged branch, a
checkout on another branch or an unreachable remote fails the release with
`sync_failure` naming the reason, and no version bump, commit, tag or publish
happens.

A failed release does not clean the registered checkout. Its summary names
the files it left uncommitted, the files that were already uncommitted
before it started, and the local commits it did not push.

**`release_pipeline_completed` payload**

| Field        | Type              | Description                     |
| ------------ | ----------------- | ------------------------------- |
| `status`     | string            | `"success"` or `"failure"`      |
| `conclusion` | string (optional) | GitHub Actions conclusion label |

## Project Lifecycle

| Type                            | Description                             |
| ------------------------------- | --------------------------------------- |
| `project_validation_completed`  | Pre-flight checks for a maintenance run |
| `project_iteration_completed`   | Iterate workflow finished               |
| `project_maintenance_completed` | Maintain workflow finished              |
| `project_changes_committed`     | Git commit created                      |
| `project_changes_pushed`        | Changes pushed to remote                |

**`project_validation_completed` payload**

| Field            | Type              | Description                                                                                                  |
| ---------------- | ----------------- | ------------------------------------------------------------------------------------------------------------ |
| `status`         | string            | `"ok"`, `"error"`, or `"skipped"`                                                                            |
| `reason`         | string (optional) | Human-readable explanation when status is not `"ok"`                                                         |
| `has_gates`      | bool (optional)   | Whether `.hone-gates.json` is present (only on `"ok"`)                                                       |
| `fast_forwarded` | int (optional)    | Commits fast-forwarded from `origin/<branch>` before work began (only on `"ok"`)                             |
| `sync_failure`   | string (optional) | Typed reason the checkout sync was refused: `"dirty_tree"`, `"diverged"`, or `"remote_unavailable"`          |
| `dry_run`        | bool (optional)   | `true` when the sync was simulated; `fast_forwarded` is then the count that would be applied                 |

**`project_iteration_completed` payload**

| Field      | Type            | Description                            |
| ---------- | --------------- | -------------------------------------- |
| `project`  | string          | Project name                           |
| `workflow` | string          | `"iterate"`                            |
| `success`  | bool            | Whether the iterate workflow succeeded |
| `summary`  | string          | Human-readable summary of the result   |
| `changes`  | bool (optional) | Whether code changes were made         |

**`project_maintenance_completed` payload**

| Field      | Type            | Description                             |
| ---------- | --------------- | --------------------------------------- |
| `project`  | string          | Project name                            |
| `workflow` | string          | `"maintain"`                            |
| `success`  | bool            | Whether the maintain workflow succeeded |
| `summary`  | string          | Human-readable summary of the result    |
| `changes`  | bool (optional) | Whether code changes were made          |
| `then_iterate` | object (optional) | The iteration requested next, as a `project_iteration_requested` payload. Present only when maintenance succeeded and the run iterates afterwards; the project run is then not finished yet |

**`project_changes_committed` payload**

| Field          | Type              | Description                                                                                                                   |
| -------------- | ----------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `cve`          | string            | CVE or `"unknown"` (from remediation path)                                                                                    |
| `message`      | string            | Git commit message used                                                                                                       |
| `push_failure` | string (optional) | Why the commit was not pushed: `"push_rejected_diverged"` (rebase onto the moved remote conflicted) or `"remote_unavailable"` |

**`project_changes_pushed` payload**

| Field | Type   | Description                                |
| ----- | ------ | ------------------------------------------ |
| `cve` | string | CVE or `"unknown"` (from remediation path) |

## Local Install

| Type                      | Description                        |
| ------------------------- | ---------------------------------- |
| `local_install_completed` | Local tool reinstallation finished |

## Maintenance Workflow

| Type                    | Payload       | Description                                                |
| ----------------------- | ------------- | ---------------------------------------------------------- |
| `iteration_requested`   | `{ project }` | Triggers the iterate sub-workflow for a validated project  |
| `maintenance_requested` | `{ project, actions? }` | Triggers the maintain sub-workflow for a validated project. `actions.iterate = true` asks for an iteration after it succeeds |

## Task Lifecycle

| Type                 | Description                                                                    |
| -------------------- | ------------------------------------------------------------------------------ |
| `task_run_started`   | Isolated one-shot task execution began                                         |
| `task_reviewed`      | Skeptical review produced a structural verdict                                 |
| `task_run_completed` | Task work was landed, durably preserved, or completed with no landing required |

**`task_run_completed` payload**

| Field              | Type               | Description                                                                                |
| ------------------ | ------------------ | ------------------------------------------------------------------------------------------ |
| `project`          | string             | Registered project name                                                                    |
| `success`          | bool               | `true` only for a `complete` verdict whose landing was not blocked                         |
| `landed`           | bool               | Whether complete or safe converging remainder work reached trunk                           |
| `summary`          | string             | Human-readable terminal summary                                                            |
| `verdict`          | string             | `complete`, `remainder`, `defect`, `blocked_on_decision`, or `runner_error`                |
| `preservation_ref` | string (optional)  | Continuation ref: landed commit SHA, or remote branch / `bundle:<path>` for preserved work |
| `land_blocked`     | string (optional)  | Why work did not land: `trunk_moved_conflict`, `trunk_moved_gates_failed`, `stale_base_conflict`, `stale_base_gates_failed`, `trunk_moved_repeatedly`, `checkout_not_ready`, `git_hook_timed_out`, or `git_failed` for landing-eligible work; `continuation_conflict` for a continuation refused before its agent session (with `runner_error`). The verdict is unchanged |
| `trunk_arrivals`   | array (optional)   | Trunk commits (`commit`, `subject`) the task branch lacked at landing, oldest first; absent when trunk did not move |
| `workspace_base`   | object (optional)  | Where the task worktree started: `commit` (its first `HEAD`) and `trunk` (the trunk commit observed while preparing it). Absent for runs that failed before preparation and for runs that predate it |
| `campaign`         | string (optional)  | Campaign that dispatched the task                                                          |
| `campaign_cycle`   | integer (optional) | Campaign cycle that dispatched the task                                                    |
| `failure_kind`     | string (optional)  | The provider failure that ended execution: `provider_unavailable` (transient: the session did not start), or the terminal `account_limit`, `account_disabled` or `authentication` (a revoked or expired login, such as Claude Code's `Failed to authenticate: OAuth session expired`, or an HTTP 401). With `provider`, `message`, `api_error_status` and `terminal`. Absent when the provider did not refuse the session |

Verdict-specific fields are `gaps[]`, `diagnosis`, `finding` plus `options[]`,
or `detail`.

## Campaign Formation

| Type                         | Description                                                  |
| ---------------------------- | ------------------------------------------------------------ |
| `campaign_advance_requested` | Request to re-evaluate a durable campaign                    |
| `campaign_advance_completed` | Formation chose done, one next objective, or escalation; or the advance stood down because the campaign was stopped |
| `campaign_paused`            | Provider unavailability paused a non-terminal campaign       |
| `campaign_escalated`         | Campaign halted for budget, failure, rule, or owner judgment |
| `campaign_completed`         | Required done evidence proved the mission complete           |
| `campaign_cancelled`         | An owner abandoned the mission before its evidence was met   |

**`campaign_cancelled` payload**

Flattens the shared terminal payload (`campaign`, `project`, `reason`,
`cycles_completed`, `cycles_landed`) so generic terminal observers parse it
unchanged, and adds the operator's disposition choices.

| Field               | Type    | Description                                                     |
| ------------------- | ------- | --------------------------------------------------------------- |
| `terminated_now`    | bool    | The in-flight workflow was aborted rather than left to finish   |
| `discard_work`      | bool    | The terminated cycle's uncommitted work was thrown away         |
| `aborted_event_id`  | string? | Root event of the aborted workflow; absent for a graceful stop  |
| `aborted_trace_id`  | string? | Trace of the aborted workflow; absent for a graceful stop       |

An aborted run never reaches trace persistence, so `aborted_event_id` is the
only handle onto its partial events in the JSONL log — `foundry trace` has
nothing to show for it. `aborted_trace_id` is what correlates the cancellation
with the work-item ledger: the killed cycle's item was recorded `running` under
that trace, and a `--now` cancellation settles it `cancelled` (see
[The work queue](../guide/work-queue.md)).

## Work-Item Ledger

The seven events of the work-item ledger. They report the same durable record at
different points in its life, so all seven share one payload shape; the event type
says which point, and `state` says where the item stands.

| Type                  | Description                                                    |
| --------------------- | -------------------------------------------------------------- |
| `work_item_submitted` | A unit of work entered the ledger; paced work arrives `queued` with the reason it waits |
| `work_item_started`   | An agent started on a ledger item                              |
| `work_item_settled`   | A ledger item reached a settled state, with its disposition     |
| `work_item_cancelled` | An operator stopped a ledger item                              |
| `work_item_disposed`  | Foundry removed, or failed to remove, a settled item's worktree and task branches |
| `work_item_held`      | An operator took a queued item out of the scheduler's hands    |
| `work_item_released`  | An operator returned a held or dependency-blocked item to the queue |

`work_item_started` pairs with `work_item_settled` rather than a
`work_item_completed`: an item does not *complete*, it settles, into a state
that may still hold an obligation. `work_item_cancelled` is emitted by
`foundry queue close` and `foundry queue cancel` on the exact item's trace,
and by `foundry campaign cancel --now --discard-work` on the aborted cycle's
trace. A plain `--now` keeps the aborted cycle open and emits
`work_item_settled` (state `preserved`, or `failed` when preserving failed) on
that trace instead.
`work_item_disposed` follows a cancellation, and a settlement that released a
ref another settled item owned. Its `disposition` records each removed and each
left worktree and branch (see
[Work reconciler](../guide/work-reconciler.md#disposal-when-an-item-settles)).

**Shared payload**

| Field         | Type              | Description                                                                       |
| ------------- | ----------------- | --------------------------------------------------------------------------------- |
| `item_id`     | string            | The item's stable `wi_…` id                                                       |
| `project`     | string            | Registered project name                                                           |
| `objective`   | string            | Task description or campaign objective the work serves                            |
| `kind`        | string            | `task`, `campaign_cycle`, `maintenance`, `major_upgrade`, `release`, `remediation` |
| `lane`        | string            | `interactive`, `campaign`, or `maintenance`                                        |
| `state`       | string            | `submitted`, `queued`, `held`, `running`, `landed`, `preserved`, `needs_decision`, `failed`, `cancelled` |
| `reason`      | string            | Why the item is in that state, in one line                                        |
| `origin`      | string            | Opaque submitter text; Foundry never interprets it                                |
| `depends_on`  | array of string   | The items this one waits on (`--after`); omitted when empty                        |
| `not_before`  | string (optional) | The earliest time the scheduler may start it                                      |
| `disposition` | object (optional) | How the item ended; present only on a settlement                                  |
| `operator_action` | object (optional) | Owner command, hostname/context in `origin`, `previous_state`, `previous_reason`, optional `previous_settled_at`; original submission origin and disposition retained |

**`disposition` fields**

| Field              | Type              | Description                                                      |
| ------------------ | ----------------- | ---------------------------------------------------------------- |
| `verdict`          | string (optional) | The reviewer's typed verdict tag, for a task-shaped settlement    |
| `landed_commit`    | string (optional) | The trunk commit the work landed as                              |
| `preservation_ref` | string (optional) | Branch or `bundle:<path>` holding unlanded work                  |
| `worktree`         | string (optional) | The isolated worktree the work ran in                            |
| `worktree_removed` | bool (optional)   | Whether that worktree was gone by settlement time                |

## Pacing

| Type             | Description                                                |
| ---------------- | ---------------------------------------------------------- |
| `pacing_paused`  | An operator paused one or more lanes; nothing in them starts |
| `pacing_resumed` | An operator resumed one or more lanes                       |

Both are emitted for the project `system`, durable and on Watch, after the
pause state is saved.

**Payload**

| Field             | Type            | Description                                        |
| ----------------- | --------------- | -------------------------------------------------- |
| `lanes`           | array of string | The lanes the request named, in lane order          |
| `paused`          | array of string | Every paused lane after the change, in lane order   |
| `operator_origin` | string          | The CLI's hostname and any `--origin` text          |

**`campaign_advance_requested` payload**

| Field          | Type              | Description                                  |
| -------------- | ----------------- | -------------------------------------------- |
| `campaign`     | string            | Campaign name                                |
| `run_event_id` | string (optional) | Typed task result that triggered the advance |
| `run_result`   | object (optional) | Full `task_run_completed` payload            |

**`campaign_advance_completed` payload**

| Field              | Type                     | Description                                                                                       |
| ------------------ | ------------------------ | ------------------------------------------------------------------------------------------------- |
| `campaign`         | string                   | Campaign name                                                                                     |
| `project`          | string                   | Registered project name                                                                           |
| `cycles_completed` | integer                  | Tasks dispatched by the campaign                                                                  |
| `cycles_landed`    | integer                  | Task results whose `task_run_completed.landed` field was `true`                                   |
| `success`          | boolean                  | `true` for a decision or a stand-down; `false` for a fault. Absent on older events, read as `true` |
| `decision`         | string                   | `done`, `advance`, `escalate`, or `stood_down`                                                    |
| `campaign_status`  | string (stood_down only) | Status that stopped the advance: `paused`, `cancelled`, `completed`, or `escalated`               |
| `objective`        | string (advance only)    | Exactly one next task objective                                                                   |
| `reason`           | string                   | Evidence or gap supporting the decision, or why the advance stood down                            |
| `prompt`           | string (optional)        | Exact prompt shown to the formation agent                                                         |
| `agent_provider`   | string (optional)        | Provider used for the formation decision                                                          |
| `gate_results`     | array                    | Results from campaign done-evidence gates                                                         |

`stood_down` means the advance applied nothing because the campaign was stopped
before its cycle result arrived or while it formed. It dispatches nothing,
changes no status and counts no cycle. Its work item settles `landed`.

## Gate Orchestration

| Type                          | Description                                               |
| ----------------------------- | --------------------------------------------------------- |
| `gate_resolution_completed`   | Gate definitions loaded from `.hone-gates.json`           |
| `preflight_completed`         | Gates passed/failed on unmodified codebase                |
| `execution_completed`         | Code changes applied (emitted by future execution blocks) |
| `gate_verification_completed` | Gates passed/failed after execution                       |
| `retry_requested`             | Gate failure triggers bounded retry                       |

**`gate_resolution_completed` payload**

| Field      | Type              | Description                                              |
| ---------- | ----------------- | -------------------------------------------------------- |
| `project`  | string            | Project name                                             |
| `workflow` | string            | `"iterate"`, `"maintain"`, or `"validate"`               |
| `gates`    | array             | Gate definitions (name, command, required, timeout_secs) |
| `actions`  | object (optional) | Forwarded actions from the trigger event                 |

**`preflight_completed` payload**

| Field             | Type   | Description                                                                                       |
| ----------------- | ------ | ------------------------------------------------------------------------------------------------- |
| `project`         | string | Project name                                                                                      |
| `workflow`        | string | Workflow that triggered the preflight                                                             |
| `all_passed`      | bool   | Whether every gate passed                                                                         |
| `required_passed` | bool   | Whether all required gates passed                                                                 |
| `results`         | array  | Per-gate results (name, command, passed, required, output, exit_code, duration_ms?, fix_applied?, logs?) |

Each `results[]` entry includes an optional `duration_ms` field (unsigned
integer) recording how long the gate command took in milliseconds. This field is
absent when loading results from events persisted before timing instrumentation
was added.

A `results[]` entry also carries an optional `fix_applied` boolean: `true` when
the gate initially failed but its `fix_command` repaired the working tree and
the re-check then passed (a self-healed gate). The field is omitted when false,
so it is absent for gates that passed clean and for events persisted before
self-healing gates were added.

The `output` field is a bounded view: at most 200 lines per command run, with
stdout and stderr tailed separately and a `--- stderr ---` line between them.
A failed gate also carries an optional `logs` array: the absolute paths of the
files under `~/.foundry/evidence/gate-logs/` that hold the complete stdout and
stderr of each command the gate ran. The field is omitted when empty, so it is
absent for passing gates and for events persisted before gate logs were added.
See [Gate output and full logs](../guide/iteration-workflow.md#gate-output-and-full-logs).

**`gate_verification_completed` payload**

| Field             | Type   | Description                                                                                       |
| ----------------- | ------ | ------------------------------------------------------------------------------------------------- |
| `project`         | string | Project name                                                                                      |
| `workflow`        | string | Originating workflow                                                                              |
| `all_passed`      | bool   | Whether every gate passed                                                                         |
| `required_passed` | bool   | Whether all required gates passed                                                                 |
| `retry_count`     | number | Current retry count (0 on first attempt)                                                          |
| `results`         | array  | Per-gate results (name, command, passed, required, output, exit_code, duration_ms?, fix_applied?, logs?) |
| `session_failure` | object (optional) | Present when the execution agent session itself failed: `message` (the execution summary, such as `plan execution failed: <message>` or `agent unavailable: <error>`), `left_work` (whether the session changed files outside `.foundry/` and auxiliary worktree paths) and `detail` (the last 20 lines, at most 2,000 characters, of the agent CLI's stderr, or of the provider's error message when stderr was empty, with obvious secrets replaced by `[redacted]`; absent when there was neither). Forwarded from `execution_completed`, which carries the same field. Absent when the session finished, including iterate's silent no-op, and on events persisted before the field was added |

Each `results[]` entry includes an optional `duration_ms` field (unsigned
integer) recording how long the gate command took in milliseconds. This field is
absent when loading results from events persisted before timing instrumentation
was added.

A `results[]` entry also carries an optional `fix_applied` boolean: `true` when
the gate initially failed but its `fix_command` repaired the working tree and
the re-check then passed (a self-healed gate). The field is omitted when false,
so it is absent for gates that passed clean and for events persisted before
self-healing gates were added.

The `output` field is a bounded view: at most 200 lines per command run, with
stdout and stderr tailed separately and a `--- stderr ---` line between them.
A failed gate also carries an optional `logs` array: the absolute paths of the
files under `~/.foundry/evidence/gate-logs/` that hold the complete stdout and
stderr of each command the gate ran. The field is omitted when empty, so it is
absent for passing gates and for events persisted before gate logs were added.
See [Gate output and full logs](../guide/iteration-workflow.md#gate-output-and-full-logs).

When the execution session failed, no gate command runs: `results` holds one
synthetic `agent_execution` entry whose `output` is the execution summary. For a
task, Review Task settles a failed session with `left_work: false` and no early
evidence in the worktree as `runner_error` without a review session.

**`retry_requested` payload**

| Field             | Type              | Description                              |
| ----------------- | ----------------- | ---------------------------------------- |
| `project`         | string            | Project name                             |
| `workflow`        | string            | Originating workflow                     |
| `retry_count`     | number            | Incremented retry count                  |
| `failure_context` | string            | Gate output from the failed verification, with each failed gate's log paths |
| `actions`         | object (optional) | Forwarded actions                        |

## Validation

| Type                   | Description                                    |
| ---------------------- | ---------------------------------------------- |
| `validation_requested` | Request to validate a project's gate health    |
| `validation_completed` | Terminal event with per-gate pass/fail results |

**`validation_requested` payload**

| Field     | Type   | Description  |
| --------- | ------ | ------------ |
| `project` | string | Project name |

**`validation_completed` payload**

| Field     | Type   | Description                                               |
| --------- | ------ | --------------------------------------------------------- |
| `project` | string | Project name                                              |
| `success` | bool   | Whether all required gates passed                         |
| `results` | array  | Per-gate results (name, passed, required, output snippet) |

## Maintenance Run Lifecycle

| Type                        | Description                                   |
| --------------------------- | --------------------------------------------- |
| `maintenance_run_started`   | A maintenance run was triggered for a project |
| `maintenance_run_completed` | All projects processed, summary available     |

**`maintenance_run_started` payload**

| Field     | Type   | Description                  |
| --------- | ------ | ---------------------------- |
| `project` | string | Project name this run covers |

**`maintenance_run_completed` payload**

| Field       | Type   | Description                                                |
| ----------- | ------ | ---------------------------------------------------------- |
| `total`     | number | Total number of projects processed                         |
| `succeeded` | number | Projects that completed successfully                       |
| `failed`    | number | Projects that encountered an error                         |
| `skipped`   | number | Projects that were skipped (already active or `skip=true`) |
| `projects`  | array  | Per-project result objects (name, status, duration_secs)   |

**`maintenance_summary_written` payload**

Emitted by `Generate Summary` after it writes a nightly run's summary.

| Field           | Type              | Description |
| --------------- | ----------------- | ----------- |
| `summary_path`  | string            | Where the summary was written |
| `fleet_failure` | object (optional) | Set when most projects failed with one agent cause: `attempted` (projects that ran), `projects` (those that failed with the cause, in name order) and `cause` (the shared agent failure, such as `agent authentication failed: Failed to authenticate: OAuth session expired and could not be refreshed`). See [Maintenance Workflow](../guide/maintenance-workflow.md#a-fleet-wide-failure) |

## Dependency Update Policy

| Type | Description |
| --- | --- |
| `dependency_review_requested` | Command: classify one project's dependency updates and plan its majors, applying nothing. Optional payload `{ "policy": "major" }` previews another policy |
| `dependency_updates_classified` | A project's direct dependencies were classified and the maintain brief decided |
| `major_upgrades_planned` | The majors lane decided each major upgrade: `dispatch`, `deduped`, `overflow`, `deferred` or `proposed` |

**`dependency_updates_classified` payload**

| Field | Type | Description |
| --- | --- | --- |
| `project` | string | Registered project name |
| `phase` | string | `before` (the maintain brief), `after` (maintenance completed) or `review` |
| `workflow` | string (optional) | `maintain` in the `before` and `after` phases |
| `success` | bool (optional) | In the `after` phase, whether maintenance succeeded |
| `classification` | object | `outdated[]` (per dependency: `ecosystem`, `manifest`, `package`, `current`, `requirement`, `in_range`, `non_major`, `major`, `hold`, `advisories`), `classified[]`, `unclassified[]`, `lapsed_holds[]`, `holds_warning`, `transitive_advisories[]`, `advisory_source` |
| `brief` | object | `policy`, `policy_set`, `apply[]`, `held_by_policy[]`, `held_by_hold[]`, `majors[]` |

In the `before` phase the payload also carries the gate-resolution fields
(`gates`, `actions` and the rest of the chain context) forward to
`Execute Maintain`.

**`major_upgrades_planned` payload**

| Field | Type | Description |
| --- | --- | --- |
| `upgrades` | array | One entry per major: `project`, `ecosystem`, `manifest`, `package`, `from`, `to`, `security`, `objective`, `command`, `status`, `reason` |
| `per_project_cap` | number | `FOUNDRY_MAJOR_TASKS_PER_PROJECT` in force |
| `per_night_cap` | number | `FOUNDRY_MAJOR_TASKS_PER_NIGHT` in force |
| `dispatch_enabled` | bool | `true` only for the nightly run at `full` throttle |
| `review` | bool | `true` for an on-demand review |
| `history_warning` | string (optional) | Set when earlier tasks could not be read for dedupe |

In the nightly run the payload also carries the
`maintenance_summary_requested` fields (`project_trace_ids`,
`skipped_projects`, `total_duration_ms`, `root_event_id`).

## Release Tag Audit

| Type                  | Description                                    |
| --------------------- | ---------------------------------------------- |
| `release_tag_audited` | Latest release tag scanned (see payload above) |

## Agent Session Lifecycle

Emitted by `foundryd` whenever a Foundry-launched Claude Code agent session
begins or ends. Used by visualisation tools (e.g. `ops-visualizer`) to show
in-flight and historical agent activity, and to locate the per-session
stream-json transcript on disk.

| Type                    | Description                                                       |
| ----------------------- | ----------------------------------------------------------------- |
| `agent_session_started` | An agent session has begun; transcript file path is included      |
| `agent_session_ended`   | The agent session has finished (success, failure, unavailable, or interrupted) |

**`agent_session_started` payload**

| Field             | Type               | Description                                                                                        |
| ----------------- | ------------------ | -------------------------------------------------------------------------------------------------- |
| `session_id`      | string             | UUID identifying this session; matches the transcript file basename                                |
| `agent_type`      | string             | Agent runtime (currently always `claude-code`)                                                     |
| `project`         | string             | Project name (may be empty in v1)                                                                  |
| `working_dir`     | string             | Absolute path of the working directory the agent ran in                                            |
| `source_log_path` | string             | Absolute path to the per-session JSONL transcript (`~/.foundry/agent-sessions/<session_id>.jsonl`) |
| `capability`      | string             | Capability label: `reasoning`, `coding`, or `quick`                                                |
| `access`          | string             | Tool access level: `read_only` or `full`                                                           |
| `started_at`      | RFC 3339 timestamp | When the session was launched                                                                      |
| `trace_id`        | string             | Correlating trace ID (may be empty in v1)                                                          |

**`agent_session_ended` payload**

| Field           | Type               | Description                                                     |
| --------------- | ------------------ | --------------------------------------------------------------- |
| `session_id`    | string             | UUID identifying this session (matches `agent_session_started`) |
| `status`        | string             | Outcome: `ok`, `agent_failed`, `unavailable`, or `interrupted` |
| `exit_code`     | number             | Process exit code (omitted when the agent could not be invoked, and for `interrupted`) |
| `ended_at`      | RFC 3339 timestamp | When the session finished; for `interrupted`, when the daemon restarted |
| `bytes_written` | number             | Total bytes streamed to the transcript file (`0` for `interrupted`) |
| `error`         | string             | Error message when `status = unavailable`; `daemon restarted` when `status = interrupted` (omitted otherwise) |

**`interrupted` sessions.** An agent session is a child process of `foundryd`,
so it dies when the daemon stops, and nothing records its end at that moment.
On the next start, before it accepts work, `foundryd` reads the last 7 days of
the event log (the same lookback as the interrupted maintenance-cycle recovery)
for `agent_session_started` events with no `agent_session_ended` for the same
`session_id`. Nothing can be running then, so each such session is dead. For
each one, `foundryd` records an `agent_session_ended` with `status`
`interrupted`, `error` `daemon restarted`, the original session's `project` and
`trace_id`, and `ended_at` set to the daemon start time. The event is persisted
to the event log and published on the Watch stream like any other. Because the
end is in the log, a later start does not end the same session again.
Unparseable lines in the log are skipped and do not stop the daemon from
starting. `usage` and `cost` are absent: nothing measured the session's last
moments.

## Initiatives and findings

Lifecycle and finding facts belong to the existing span. Steering requests
open an admitted workflow; the decision fact and action request retain its
causation and initiative source.

| Type | Meaning |
| --- | --- |
| `initiative_advance_requested` | Request one read-only steering assessment |
| `initiative_steered` | Retain the assessment prompt, provider and one typed decision |
| `initiative_action_requested` | Apply the durable admitted steering action |
| `initiative_owner_action_recorded` | Record a direct owner hold, milestone or member override |
| `initiative_added` | An initiative and its member references entered the store |
| `initiative_decided` | An owner decision was recorded for applicable members |
| `initiative_completed` | The owner affirmed the shared outcome |
| `initiative_cancelled` | The owner stopped the initiative and its members |
| `finding_recorded` | A typed finding became available to initiative members |
| `finding_consumed` | A member cycle landed after its formation saw a finding |

Initiative lifecycle payloads include `initiative`, `outcome`, `projects`,
`intent_refs`, `members`, `status`, `authorized_by` and `budget`. Owner actions
also retain `reason`, `decision` or `applicable_members` as applicable.
Readers can render the initiative and its member references directly.

`finding_recorded` retains `id`, `finding_id`, `initiative`, `from`, `to`,
`kind`, `text`, `refs`, `consumed_by` and `recorded_at`. The source records its
kind and ID. Automatic reviewer gaps and defect diagnoses identify the cycle
and the result event. The source envelope names the initiative.

`finding_consumed` includes `initiative`, `finding_id`, `member`,
`work_item_id` and the updated `finding` with its consumption records.
Consumption follows an actual landing. Forming or preserving a cycle emits no
consumption fact.

`initiative_advance_requested` carries `initiative`, an optional pinned `member`,
`operator_origin` and `trigger_id`. A follow-up request also carries
`follow_up_of`, with `steer_id` (the steer whose step caused it) and `step`
(that steer's decision, such as `relay`). Foundry requests one only after an
applied hold, relay, ask, escalate or stage while a member stays eligible, and
never after a follow-up. Roots are paced on the campaign lane and
deduplicated per initiative. A distinct trigger during assessment is retained
for a subsequent assessment.

`initiative_steered` carries `success`, `outcome`, `error`, `initiative`,
`steer_id`, `prompt`, `decision`, `provider` and the optional durable `action`.
It also carries `reason` when nothing changed, `eligible_members` when the
precheck found members that can advance, and `follow_up_of` when the assessment
was a follow-up. Its decision is exactly one of
`advance`, `dispatch`, `hold`, `relay`, `ask`, `escalate`, `stage`, `done` or
`wait`. Only `applied` requests an action; every other outcome admits no work.

| `outcome` | `success` | Detail | Assessment work item |
| --- | --- | --- | --- |
| `applied` | true | none | `landed` |
| `waited` | true | `reason` | `landed`, reason `steering waited: <reason>` |
| `no_op` | true | `reason` | `landed`, reason `steering decision already in force: <reason>` |
| `skipped` | true | `reason`; no agent ran, so `prompt` is empty | `landed`, reason `steering skipped: <reason>` |
| `rejected` | true | `error` holds the guard's message | `cancelled`, reason `steering rejected: <message>` |
| `stale` | true | `error` | `landed`; a fresh `initiative_advance_requested` follows |
| `failed` | false | `error` | `failed` |

`initiative_action_requested` carries the persisted `action`, including its
identity, initiative, typed decision, provider pairing and context fingerprint.
The admission boundary compares current state before dispatch. Replay uses
that identity to acknowledge the same work rather than dispatch it again.
Audit findings also retain `audit` with the intent reference, classification,
registered project, checked paths and explanation. Tracker close proposals
remain on the initiative; slice 1 does not write Tracker state.

`initiative_owner_action_recorded` carries `initiative`, `action_id`,
`operator_origin` and a typed `action` (`hold`, `milestone` or
`member_override`). It is emitted after persistence and does not activate
steering. The event envelope records its timestamp and identity.
