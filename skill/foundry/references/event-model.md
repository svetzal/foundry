# Foundry Event Model Reference

## Event Structure

Every event in Foundry has this shape:

```json
{
  "id": "evt_a1b2c3d4e5f6",
  "event_type": "project_iteration_requested",
  "project": "my-project",
  "occurred_at": "2026-03-29T12:34:56.789Z",
  "recorded_at": "2026-03-29T12:34:56.789Z",
  "throttle": 0,
  "payload": {}
}
```

- **id** — Deterministic SHA256 hash of (event_type, project, occurred_at,
  payload), prefixed `evt_`. Same inputs always produce the same ID.
- **throttle** — 0 = Full, 1 = DryRun. Propagated through the entire chain.
- **payload** — Event-specific JSON. Completion events use
  `"success": true/false`.

> **Tracing:** Every event also carries `trace_id`, `span_id`, `parent_span_id`,
> and `causation_id` fields used for OTel-shaped nested tracing and domain
> causality. Campaign task-side events also carry `campaign_cycle`, so cycles
> remain distinguishable when campaigns run concurrently in the same project.
> See `book/src/architecture/tracing.md` for details.

## Executive updates

An `executive_investigation_updated` event carries the investigation ID and
state. Read `ListExecutiveInvestigations` for its title, kind, question, outcome,
history and linked work. `ReplyExecutiveInvestigation` answers a question with an
`option_id`, text, or both. The operator page uses the same record after a
browser reconnect or daemon restart.

The same event also announces that a stopped work item has another holder or
next step (`WorkItem.care`) when no investigation changed. Then
`investigation_id` and `state` are empty and `work_item_ids` names the items. A
pass sends at most one of these, and none when nothing changed. The event is
sent on `Watch` only; it is not in the event log.

## Naming Conventions

Events follow four suffix categories:

| Category        | Suffix                   | Meaning                                                   |
| --------------- | ------------------------ | --------------------------------------------------------- |
| Command         | `*Requested`             | Intent — someone or something wants action taken          |
| Lifecycle start | `*Started`               | A multi-step operation began                              |
| Lifecycle end   | `*Completed`             | An operation finished (check payload for success/failure) |
| Domain fact     | Specific past participle | A meaningful domain event where the verb adds clarity     |

Rules:

- Commands are always `*Requested` — never `*Triggered`.
- `*Completed` is the default for lifecycle endpoints.
- `*Started`/`*Completed` must pair.
- Noun form for compound prefixes (e.g., `ProjectIterationCompleted`, not
  `ProjectIterateCompleted`).
- Payload boolean results use `success` (not `passed` or other variants).

## Complete Event Type List

Event types use PascalCase in code and snake_case on the wire (e.g.,
`ReleaseRequested` → `release_requested`).

### Vulnerability Remediation Workflow

| Event                      | Category        |
| -------------------------- | --------------- |
| `ScanRequested`            | Command         |
| `VulnerabilityDetected`    | Domain fact     |
| `MainBranchAudited`        | Domain fact     |
| `ReleaseTagAudited`        | Domain fact     |
| `RemediationStarted`       | Lifecycle start |
| `RemediationCompleted`     | Lifecycle end   |
| `ReleaseRequested`         | Command         |
| `ReleaseCompleted`         | Lifecycle end   |
| `ReleasePipelineCompleted` | Lifecycle end   |
| `LocalInstallCompleted`    | Lifecycle end   |

### Project Lifecycle (Cross-workflow)

| Event                         | Category      |
| ----------------------------- | ------------- |
| `ProjectValidationCompleted`  | Lifecycle end |
| `ProjectIterationCompleted`   | Lifecycle end |
| `ProjectMaintenanceCompleted` | Lifecycle end |
| `ProjectChangesCommitted`     | Domain fact   |
| `ProjectChangesPushed`        | Domain fact   |

### Workflow Triggers

| Event                         | Category |
| ----------------------------- | -------- |
| `ProjectIterationRequested`   | Command  |
| `ProjectMaintenanceRequested` | Command  |
| `ExecutionRequested`          | Command  |
| `ValidationRequested`         | Command  |
| `DriftAssessmentRequested`    | Command  |
| `PipelineCheckRequested`      | Command  |

### Task Lifecycle

| Event              | Category        |
| ------------------ | --------------- |
| `TaskRunStarted`   | Lifecycle start |
| `TaskReviewed`     | Domain fact     |
| `TaskRunCompleted` | Lifecycle end   |

### Agent Sessions

| Event                 | Category        |
| --------------------- | --------------- |
| `AgentSessionStarted` | Lifecycle start |
| `AgentSessionEnded`   | Lifecycle end   |

Both carry `session_id`. `AgentSessionEnded.status` is `ok`, `agent_failed`,
`unavailable`, or `interrupted`. An agent session dies when `foundryd` stops,
and nothing records its end then. On the next start, before it accepts work,
`foundryd` looks back 7 days in the event log for sessions with a start and no
end. It records an `AgentSessionEnded` for each, with status `interrupted`,
`error` `daemon restarted`, the original session's project and trace, and
`ended_at` set to the daemon start time. These ends are in the log, so a later
start does not end the same session again.

### Work-Item Ledger

One durable record per unit of work Foundry dispatched, in
`~/.foundry/work-items.json`. `WorkItemStarted` pairs with `WorkItemSettled`
rather than a `*Completed`: an item does not complete, it settles into a state
that may still hold an obligation (`preserved`, `needs_decision`, `failed`).

| Event               | Category        |
| ------------------- | --------------- |
| `WorkItemSubmitted` | Domain fact     |
| `WorkItemStarted`   | Lifecycle start |
| `WorkItemSettled`   | Domain fact     |
| `WorkItemCancelled` | Domain fact     |
| `WorkItemHeld`      | Domain fact     |
| `WorkItemReleased`  | Domain fact     |

Each carries `item_id`, `project`, `objective`, `kind` (`task`,
`campaign_cycle`, `maintenance`, `major_upgrade`, `release`, `remediation`),
`lane` (`interactive`, `campaign`, `maintenance`), `state`, `reason`,
`origin`, and for paced work `depends_on` and `not_before`; a settlement also
carries a `disposition` with the verdict, the landed commit or preservation
ref, the worktree path and whether it was removed.

Task-shaped work (`task`, `campaign_cycle`, `major_upgrade`, a resume child)
is submitted `queued` with the reason it waits on; `WorkItemStarted` comes
from the pacing scheduler when the rules allow. `WorkItemHeld` and
`WorkItemReleased` are `foundry queue hold` and `foundry queue release`.

### Pacing

| Event           | Category    |
| --------------- | ----------- |
| `PacingPaused`  | Domain fact |
| `PacingResumed` | Domain fact |

Emitted for the project `system` by `foundry pacing pause | resume | drain`
after the pause state is saved; each carries `lanes` (the lanes named),
`paused` (every paused lane afterwards) and `operator_origin`.

`WorkItemCancelled` is also emitted by `foundry queue close` for open items
and `foundry queue cancel` for submitted/queued items. These select an exact id,
retain prior evidence and disposition, and record operator context separately
from submission origin. They never abort running work or dispose of preserved work.

`foundry campaign cancel --now` kills the in-flight cycle so no
`TaskRunCompleted` can settle its item. Without `--discard-work` the item is
kept for the owner: it settles `preserved` on the pushed branch or bundle
(`failed` when preserving failed), records owner action `campaign_cancel`, and
emits `WorkItemSettled`; the campaign's terminal sweep never closes it. With
`--discard-work` it settles `cancelled` with the operator's `--reason` and emits
`WorkItemCancelled`. Either event rides the aborted cycle's trace rather than
the cancellation's. A graceful
cancel lets its cycle finish; when that cycle settles open, it settles
`cancelled` because its campaign is cancelled.

A campaign also emits `WorkItemCancelled` for cycles it has moved past, on each
cycle's own trace and without an operator action. When the scheduler
starts a later cycle, earlier open cycles of the same campaign settle `cancelled` with
`carried forward by campaign <name> cycle <n> (<item id>)`. When the campaign
completes or is cancelled, its remaining open cycles settle with `campaign
<name> completed` or `campaign <name> cancelled`. The campaign's open
formation runs (`workflow` items with its source) settle the same way. Items
without a typed
campaign source are never touched, and preservation evidence is kept.

Read the ledger with `foundry queue` (running, queued, stopped and the newest 20
settled items), `foundry queue open` (only what has stopped, by who settles it:
the owner or Foundry) and
`foundry queue show <item_id>` (one item's full record, followed by that item's
own `work_item_*` events from the durable event log — selected by payload
`item_id`, never by trace or project, oldest first). All three take `--json`
and `--offline`, and all three are read-only.

### Campaign Formation

| Event                      | Category      |
| -------------------------- | ------------- |
| `CampaignAdvanceRequested` | Command       |
| `CampaignAdvanceCompleted` | Lifecycle end |
| `CampaignPaused`           | Domain fact   |
| `CampaignEscalated`        | Domain fact   |
| `CampaignCompleted`        | Lifecycle end |

### Run Lifecycle

| Event                       | Category                               |
| --------------------------- | -------------------------------------- |
| `MaintenanceCycleStarted`   | Lifecycle start (system-level fan-out) |
| `MaintenanceCycleCompleted` | Lifecycle end (system-level fan-out)   |
| `ProjectRunStarted`         | Lifecycle start (per-project)          |
| `ProjectRunCompleted`       | Lifecycle end (per-project)            |

### Gate Orchestration

| Event                       | Category      |
| --------------------------- | ------------- |
| `GateResolutionCompleted`   | Lifecycle end |
| `PreflightCompleted`        | Lifecycle end |
| `ExecutionCompleted`        | Lifecycle end |
| `GateVerificationCompleted` | Lifecycle end |
| `RetryRequested`            | Command       |
| `SummarizeCompleted`        | Lifecycle end |

### Iterate Workflow (Phase 3)

| Event                   | Category      |
| ----------------------- | ------------- |
| `CharterCheckCompleted` | Lifecycle end |
| `AssessmentCompleted`   | Lifecycle end |
| `TriageCompleted`       | Lifecycle end |
| `PlanCompleted`         | Lifecycle end |

### Pipeline Health Check

| Event             | Category    |
| ----------------- | ----------- |
| `PipelineChecked` | Domain fact |

### Trunk CI Watch

| Event            | Category    |
| ---------------- | ----------- |
| `TrunkCiChecked` | Domain fact |

### Drift Scout

| Event                      | Category      |
| -------------------------- | ------------- |
| `DriftAssessmentCompleted` | Lifecycle end |

### Dependency Update Policy

| Event                         | Category                                      |
| ----------------------------- | --------------------------------------------- |
| `DependencyReviewRequested`   | Command (span opener) — `foundry deps`        |
| `DependencyUpdatesClassified` | Domain fact — phase `before`, `after`, `review` |
| `MajorUpgradesPlanned`        | Domain fact — the majors lane's decisions     |

### Ops Digest Formation

| Event                 | Category                      |
| --------------------- | ----------------------------- |
| `OpsDigestStarted`    | Lifecycle start (span opener) |
| `OpsObserved`         | Domain fact                   |
| `OpsSummaryCompleted` | Lifecycle end                 |
| `OpsDigestCompleted`  | Lifecycle end                 |

## Key Payload Fields by Event

| Event                         | Key Payload Fields                                                                                                                              |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `VulnerabilityDetected`       | `cve`, `vulnerable`, `dirty`, `package`, `severity`                                                                                             |
| `GateResolutionCompleted`     | `project`, `workflow` ("iterate"/"maintain"/"validate"), `gates[]`, `actions`                                                                   |
| `PreflightCompleted`          | `all_passed`, `required_passed`, `results[]`, `workflow`                                                                                        |
| `ExecutionCompleted`          | `success`, `workflow`, `summary`                                                                                                                |
| `GateVerificationCompleted`   | `required_passed`, `all_passed`, `retry_count`, `results[]`                                                                                     |
| `CharterCheckCompleted`       | `success`, `sources[]`, `guidance`                                                                                                              |
| `AssessmentCompleted`         | `success`, `severity`, `principle`, `category`, `assessment`                                                                                    |
| `TriageCompleted`             | `accepted`, `reason`                                                                                                                            |
| `DriftAssessmentCompleted`    | `candidate_count`, `high_value_count`, `candidates[]`                                                                                           |
| `ProjectIterationCompleted`   | `success`, `project`                                                                                                                            |
| `ProjectMaintenanceCompleted` | `success`, `project`, `then_iterate?` (the iteration that follows in the same run)                                                              |
| `MaintenanceCycleCompleted`   | `project_count`, `skipped_count`, `projects[]`, `root_event_id` (service-level fan-out only)                                                    |
| `PipelineChecked`             | `passing`, `logs`                                                                                                                               |
| `TrunkCiChecked`              | `project`, `item_id`, `commit`, `state` (`passed`/`failed`/`no_run`/`unavailable`), `run_url?`, `failing_jobs[]`, `follow_up?`                  |
| `ReleaseCompleted`            | `release` ("patch"/"manual"), `new_tag`, `success`, `cve` (vuln path only), `left_uncommitted?` (failed release)                                |
| `ReleasePipelineCompleted`    | `success`, `new_tag`                                                                                                                            |
| `LocalInstallCompleted`       | `success`                                                                                                                                       |
| `OpsObserved`                 | `proceed`, `new_event_count`, `anomaly_present`, `new_watermark?`, `events[{id, event_type, occurred_at, domain, urgency?, summary?, client?}]` |
| `OpsSummaryCompleted`         | `markdown`, `event_count`, `new_watermark?`                                                                                                     |
| `OpsDigestCompleted`          | `success`, `skipped`, `digest_path?`, `event_count`                                                                                             |
| `TaskReviewed`                | `objective`, `review`, `gate_results[]`, structural verdict fields, `campaign?`                                                                 |
| `TaskRunCompleted`            | `success`, `landed`, `summary`, `preservation_ref?`, `land_blocked?`, `trunk_arrivals?`, structural verdict fields, `campaign?`                                                  |
| `CampaignAdvanceRequested`    | `campaign`, `run_event_id?`, `run_result?`                                                                                                      |
| `CampaignAdvanceCompleted`    | `campaign`, `cycles_completed`, `cycles_landed`, `success`, `decision` (`done`/`advance`/`escalate`/`stood_down`), `campaign_status?`, `objective?`, `reason` |
| `CampaignEscalated`           | `campaign`, `reason`, `cycles_completed`, `cycles_landed`                                                                                       |
| `CampaignCompleted`           | `campaign`, `reason`, `cycles_completed`, `cycles_landed`                                                                                       |

A resumed task records `resumes` on its own work-item lifecycle payloads.
Only actual landing with a commit can append `WorkItemSettled` for the exact
linked preserved parent. Nonlanding outcomes and owner-cancelled parents do
not produce a parent settlement. Existing lifecycle history is retained.

Nightly major continuations use those same admission and settlement events.
The planner selects a preserved ledger obligation by exact registered project,
package and target version. The child's lifecycle payloads carry the exact
`resumes` id and original objective, with `kind: major_upgrade`,
`lane: maintenance` and origin `nightly majors lane`, without an operator action.
Successful lifecycle appends remain durable and visible on Watch even if a
later admission step fails; failed appends are never advertised. A failed
selected continuation creates no fresh replacement execution.

After a task actually lands, Foundry also checks that registered project's
other open ledger items (`preserved`, `needs_decision` or `failed`) that
recorded a preservation ref against the registered trunk branch, using the
registered checkout path. A preserved commit reachable from trunk, a nonempty
set of commits whose patches are all matched by `git cherry`, or a commit that
`git merge-tree --write-tree` merges into trunk cleanly with trunk's own tree
as the result (content containment, Git 2.38 or later), settles `landed`. A
`needs_decision` or `failed` item settles only when its preserved tip was
committed after the item started; a run that made no commits keeps its
question or fault open. Its `landed_commit` is the verified trunk commit and
its reason is exactly `superseded by <commit>`, whichever proof succeeded. The appended `work_item_settled` event carries
that item's exact id, project and original trace. Objective, submission origin,
`resumes` and prior preservation evidence remain intact; no preserved ref,
bundle or worktree is deleted.

This check runs only after actual task landing. Failed, blocked, preserved and
no-landing task results do not trigger it. It checks only open items with a
preservation ref in the same registered project; owner-cancelled items remain
cancelled. A repeated
terminal does not append another settlement. The ledger is reloaded under the
shared write gate before saving, so concurrent owner actions and unrelated
updates are retained. A failed save emits no settlement.

Missing refs or objects, failed Git commands, preserved changes that trunk
does not hold (unmatched patches whose merge into trunk conflicts or would
still change trunk's tree), and ambiguous evidence leave the item open with an
explicit supersession diagnostic in the settlement block's result and
structured log. When patch equivalence and content containment both fail, the
diagnostic gives each reason. Empty Git output is never proof. Local branch refs and
commit ids are checked directly. Branch names are also checked by exact name
on `origin` when configured, without fetching; conflicting local and remote
heads remain unresolved. A remote-only head must already have locally available
objects. A bundle must advertise exactly one head and that commit must already be
locally available. Patch comparison and content containment require complete,
shared history; patch comparison rejects merge commits that `git cherry` cannot
account for. Queue show and JSON
expose the persisted commit and reason through the daemon's read path.
Scheduled invocation and the reporting reconciler are not delivered by this
landing-triggered check.

### Work reconciliation

`foundry queue reconcile` requires the daemon and prints that invocation's
report; `--offline` is rejected. `--prune-branches` also deletes orphan
`foundry-task/*` branches that origin's registered branch is proved to
contain, reported as `pruned_branch`; the scheduled run never prunes. The canonical `work-reconciler` sentinel uses
`30 */3 * * *` and pairs `work_reconcile_started` with `work_reconcile_completed`.
Inventory reports exact IDs, paths, branch refs and registered-trunk status.
Conservative supersession may settle open work with a preservation ref without a task landing;
concurrent owner changes win, and preservation evidence is retained. No cleanup
or agent invocation occurs. Errors surface as INTERNAL, and anomaly findings
force ops observation below its normal volume threshold. Reports use
`FOUNDRY_RECONCILE_DIR` (default `~/.foundry/reconcile`).

### Initiatives and findings

| Event | Category | Main payload fields |
| --- | --- | --- |
| `InitiativeAdvanceRequested` | Workflow root | `initiative`, optional `member`, `operator_origin`, `trigger_id`, optional `follow_up_of` (`steer_id`, `step`) |
| `InitiativeSteered` | Domain fact | `success`, `outcome` (`applied`, `waited`, `no_op`, `skipped`, `rejected`, `stale`, `failed`), `error`, `initiative`, `steer_id`, exact `prompt`, typed `decision`, `provider`, optional durable `action`, `reason`, `eligible_members`, `follow_up_of` |
| `InitiativeActionRequested` | Control | Durable `action` identity, typed decision, stage providers and context fingerprint |
| `InitiativeOwnerActionRecorded` | Domain fact | `initiative`, `action_id`, `operator_origin`, typed owner `action` (`hold`, `milestone`, `member_override`) |
| `InitiativeAdded` | Domain fact | `initiative`, `outcome`, `projects`, `members`, `status`, `budget` |
| `InitiativeDecided` | Domain fact | Initiative fields, `decision`, `applicable_members` |
| `InitiativeCompleted` | Domain fact | Initiative fields, `reason` |
| `InitiativeCancelled` | Domain fact | Initiative fields, `reason` |
| `FindingRecorded` | Domain fact | `id`, `finding_id`, `initiative`, `from`, `to`, `kind`, `text`, `refs`, `consumed_by`, `recorded_at` |
| `FindingConsumed` | Domain fact | `initiative`, `finding_id`, `member`, `work_item_id`, updated `finding` |

Lifecycle and finding facts do not open spans. Steering roots are admitted
on the campaign lane and deduplicated per initiative. Distinct triggers during
assessment survive as a pending rerun. Initiative member cycles carry a typed
`source` with `kind: initiative`, `ref: <name>` and their cycle number.
The payload retains `campaign` and `campaign_cycle` so members stay explicit.
Formation and task context carry `providers`, the brief path/hash, bounded
findings and the exact `finding_ids`. A consumption fact follows a landing,
never formation alone or preservation.

Integration results retain exact trunk commits, host, command exit status and
capture logs in the initiative record. Failed integration checks record
findings before steering chooses its next action. `InitiativeSteered` also
retains `stage`, `done` and `wait` decisions. A `rejected` steer settles its
work item `cancelled` with the guard's reason; only `failed` settles `failed`. A `done` decision proposes completion;
only successful owner-confirmed completion emits `InitiativeCompleted`.
Tracker closure receipts are exposed by typed initiative reads and retained
for retry after a partial failure.

### Initiative status notes

`initiative_status_recorded` records a durable, nonbinding observation.
It carries the initiative name and the status note, with its text and time.
It does not request steering or change questions, budgets, holds or campaigns.
`initiative_decided` records binding policy and the explicit `question_ids`
answered by that decision. An empty list means no questions were answered.

Initiative and finding events prompt a check for outstanding Tracker reports.
The daemon also checks at startup and every minute. Reports describe the
latest saved state and can combine several events.

A publication uses the same initiative events. The derivation source retains
the number, journey and interaction across restarts. A changed checkpoint
can skip assessment with an owner question. Withdrawal records a status
note and cancels the initiative. Cancelled ledger items emit
`work_item_cancelled`. Completion of that
initiative does not imply a change to the working screenplay.

The optional `completion_confirmation.journey_execution_id` records the
owner's selection. Delivery retains that ID across restarts. Foundry checks
that Tracker returned available evidence for the journey and revision
before it marks the report delivered.

The optional `completion_confirmation.deployment_installation` identifies
the installation that answered the fresh revision check. Read it with
`confirmed_at` and the reviewed repository revision. Delivery retries keep
the same observation. An absent installation carries no deployment claim.

### Operational recovery

`campaign_recovery_recorded` and `initiative_recovery_recorded` retain typed
operational blockers separately from owner questions.
`campaign_recovery_rechecked` and `initiative_recovery_rechecked` retain
recheck evidence. They do not create owner policy.
A successful recheck can emit the existing campaign or initiative assessment
request. Existing admission, pacing and execution guards still apply.
Task verdict `blocked_on_recovery` preserves work and carries the typed cause.
